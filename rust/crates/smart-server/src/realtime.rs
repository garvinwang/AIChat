//! Native WebSocket realtime (/ws) + Redis Pub/Sub fan-out (task 4.3).
//!
//! Every server instance subscribes to the single Redis channel `smart:realtime`.
//! Emit helpers (called from sync code paths) enqueue an envelope to a publisher task
//! which PUBLISHes it to Redis; each instance's subscriber broadcasts the envelope to
//! its local WebSocket clients. Envelope JSON:
//!   { "kind": "conversation", "tenantId": "...", "audience": "tenant", "conversationId": "...", "payload": {...} }
//!   { "kind": "lead" | "job" | "billing", "tenantId": "...", "audience": "tenant", "payload": {...} }
//!   { "kind": "platform", "tenantId": "<platform>", "audience": "platform_ops", "payload": {...} }
//! WS frames are `{ "event": "<name>", "payload": {...} }`.
//!
//! Delivery rule: only envelopes whose `tenantId` equals the connection's tenant are
//! forwarded, and `audience = platform_ops` envelopes additionally require the connection
//! to hold platform operations authorization (super_admin/ops, password changed, platform tenant).

use crate::auth::{parse_cookie_header, state_crypto};
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

const CHANNEL: &str = "smart:realtime";

fn default_audience() -> String {
    "tenant".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeEnvelope {
    pub kind: String,
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default = "default_audience")]
    pub audience: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

struct Hub {
    outbound: mpsc::UnboundedSender<RealtimeEnvelope>,
    local: broadcast::Sender<RealtimeEnvelope>,
    invalidate: broadcast::Sender<String>,
}

static HUB: OnceLock<Hub> = OnceLock::new();

/// Idempotently starts publisher/subscriber background tasks.
pub fn start(redis_url: &str) {
    if HUB.get().is_some() {
        return;
    }
    let (local_tx, _) = broadcast::channel::<RealtimeEnvelope>(512);
    let (out_tx, out_rx) = mpsc::unbounded_channel::<RealtimeEnvelope>();
    let (inv_tx, _) = broadcast::channel::<String>(64);
    if HUB
        .set(Hub {
            outbound: out_tx,
            local: local_tx.clone(),
            invalidate: inv_tx,
        })
        .is_err()
    {
        return;
    }
    let url_pub = redis_url.to_string();
    let local_fallback = local_tx.clone();
    tokio::spawn(async move {
        publisher_loop(url_pub, out_rx, local_fallback).await;
    });
    let url_sub = redis_url.to_string();
    tokio::spawn(async move {
        subscriber_loop(url_sub, local_tx).await;
    });
}

async fn publisher_loop(
    redis_url: String,
    mut rx: mpsc::UnboundedReceiver<RealtimeEnvelope>,
    local: broadcast::Sender<RealtimeEnvelope>,
) {
    let mut conn: Option<ConnectionManager> = None;
    while let Some(env) = rx.recv().await {
        let payload = match serde_json::to_string(&env) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let mut delivered = false;
        for attempt in 0..2 {
            if conn.is_none() {
                if let Ok(client) = redis::Client::open(redis_url.as_str()) {
                    if let Ok(c) = client.get_connection_manager().await {
                        conn = Some(c);
                    }
                }
            }
            if let Some(c) = conn.as_mut() {
                let res: Result<i64, redis::RedisError> = redis::cmd("PUBLISH")
                    .arg(CHANNEL)
                    .arg(&payload)
                    .query_async(c)
                    .await;
                if res.is_ok() {
                    delivered = true;
                    break;
                }
                conn = None;
            }
            if attempt == 0 {
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }
        if !delivered {
            // Redis unavailable: keep single-instance realtime working.
            let _ = local.send(env);
        }
    }
}

async fn subscriber_loop(redis_url: String, local: broadcast::Sender<RealtimeEnvelope>) {
    loop {
        let Ok(client) = redis::Client::open(redis_url.as_str()) else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        match client.get_async_pubsub().await {
            Ok(mut pubsub) => {
                if pubsub.subscribe(CHANNEL).await.is_ok() {
                    loop {
                        let next = pubsub.on_message().next().await;
                        let Some(msg) = next else { break };
                        let Ok(text) = msg.get_payload::<String>() else {
                            continue;
                        };
                        if let Ok(env) = serde_json::from_str::<RealtimeEnvelope>(&text) {
                            let _ = local.send(env);
                        }
                    }
                }
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn subscribe() -> broadcast::Receiver<RealtimeEnvelope> {
    match HUB.get() {
        Some(h) => h.local.subscribe(),
        None => {
            let (tx, rx) = broadcast::channel(1);
            drop(tx);
            rx
        }
    }
}

fn subscribe_invalidate() -> broadcast::Receiver<String> {
    match HUB.get() {
        Some(h) => h.invalidate.subscribe(),
        None => {
            let (tx, rx) = broadcast::channel(1);
            drop(tx);
            rx
        }
    }
}

/// Ask all local WS connections of an admin user to close (disabled / password reset / demoted).
pub fn disconnect_user(admin_user_id: &str) {
    if let Some(h) = HUB.get() {
        let _ = h.invalidate.send(admin_user_id.to_string());
    }
}

fn publish_env(env: RealtimeEnvelope) {
    if let Some(hub) = HUB.get() {
        if hub.outbound.send(env.clone()).is_err() {
            let _ = hub.local.send(env);
        }
    } else {
        tracing::debug!(kind = %env.kind, "realtime emit before hub start (ignored)");
    }
}

pub fn emit_conversation_updated(conversation_id: &str, tenant_id: &str, payload: Value) {
    publish_env(RealtimeEnvelope {
        kind: "conversation".to_string(),
        tenant_id: tenant_id.to_string(),
        audience: "tenant".to_string(),
        conversation_id: Some(conversation_id.to_string()),
        job_id: None,
        payload,
    });
}

pub fn emit_lead_captured(tenant_id: &str, payload: Value) {
    publish_env(RealtimeEnvelope {
        kind: "lead".to_string(),
        tenant_id: tenant_id.to_string(),
        audience: "tenant".to_string(),
        conversation_id: None,
        job_id: None,
        payload,
    });
}

pub fn emit_job_updated(job_id: &str, tenant_id: &str, payload: Value) {
    publish_env(RealtimeEnvelope {
        kind: "job".to_string(),
        tenant_id: tenant_id.to_string(),
        audience: "tenant".to_string(),
        conversation_id: None,
        job_id: Some(job_id.to_string()),
        payload,
    });
}

/// Customer billing refresh hint (no order details, only a status refresh prompt).
pub fn emit_billing_updated(tenant_id: &str, payload: Value) {
    publish_env(RealtimeEnvelope {
        kind: "billing".to_string(),
        tenant_id: tenant_id.to_string(),
        audience: "tenant".to_string(),
        conversation_id: None,
        job_id: None,
        payload,
    });
}

/// Platform operations event (new application / payment reported / tenant suspended).
/// Only delivered to connections holding platform operations authorization.
pub fn emit_platform_event(payload: Value) {
    publish_env(RealtimeEnvelope {
        kind: "platform".to_string(),
        tenant_id: crate::tenant::platform_tenant_id().to_string(),
        audience: "platform_ops".to_string(),
        conversation_id: None,
        job_id: None,
        payload,
    });
}

fn extract_ws_token(headers: &HeaderMap, q: &HashMap<String, String>) -> String {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(rest) = auth.strip_prefix("Bearer ") {
            let t = rest.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    if let Some(t) = q.get("token").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return t.to_string();
    }
    if let Some(t) = q.get("access_token").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return t.to_string();
    }
    parse_cookie_header(headers.get("cookie").and_then(|v| v.to_str().ok()))
        .get("smart_session")
        .cloned()
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
struct WsIdentity {
    admin_user_id: String,
    tenant_id: String,
    is_platform_ops: bool,
}

impl WsIdentity {
    fn may_receive(&self, env: &RealtimeEnvelope) -> bool {
        if env.tenant_id != self.tenant_id {
            return false;
        }
        if env.audience == "platform_ops" && !self.is_platform_ops {
            return false;
        }
        true
    }
}

/// GET /ws — native WebSocket endpoint for the admin console.
pub async fn ws_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let dev_bypass = std::env::var("AUTH_DEV_BYPASS").as_deref() == Ok("true")
        && state.cfg.node_env != "production";
    let identity = if dev_bypass {
        WsIdentity {
            admin_user_id: "dev-bypass".to_string(),
            tenant_id: crate::tenant::platform_tenant_id().to_string(),
            is_platform_ops: true,
        }
    } else {
        let token = extract_ws_token(&headers, &q);
        if token.is_empty() {
            return Err(ApiError::Unauthorized(
                "请先登录客服管理后台".into(),
            ));
        }
        let crypto = state_crypto(&state);
        let Some(payload) = crypto.verify_jwt(&token) else {
            return Err(ApiError::Unauthorized("登录状态已过期，请重新登录".into()));
        };
        let row = sqlx::query(
            "SELECT u.id, u.tenant_id, u.role, u.status, u.must_change_password,
                    u.password_updated_at, t.kind AS tenant_kind
             FROM admin_users u
             JOIN tenants t ON t.id = u.tenant_id
             WHERE u.id = $1::uuid",
        )
        .bind(&payload.sub)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        let Some(row) = row else {
            return Err(ApiError::Unauthorized("登录状态已过期，请重新登录".into()));
        };
        let status: String = row.try_get("status").unwrap_or_default();
        if status != "active" {
            return Err(ApiError::Unauthorized("该账号已被停用".into()));
        }
        let pwd_changed: Option<chrono::DateTime<chrono::Utc>> = row
            .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("password_updated_at")
            .ok()
            .flatten();
        if let Some(p) = pwd_changed {
            if payload.iat < p.timestamp() {
                return Err(ApiError::Unauthorized("密码已变更，请重新登录".into()));
            }
        }
        let must_change: bool = row
            .try_get::<Option<bool>, _>("must_change_password")
            .ok()
            .flatten()
            .unwrap_or(false);
        if must_change {
            return Err(ApiError::Coded {
                status: axum::http::StatusCode::FORBIDDEN,
                code: "PASSWORD_CHANGE_REQUIRED".into(),
                message: "首次登录须先修改初始密码".into(),
            });
        }
        let role: String = row.try_get("role").unwrap_or_default();
        let tenant_kind: String = row
            .try_get::<Option<String>, _>("tenant_kind")
            .ok()
            .flatten()
            .unwrap_or_else(|| "customer".to_string());
        let id: uuid::Uuid = row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
        let tenant_id: uuid::Uuid = row
            .try_get("tenant_id")
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        WsIdentity {
            admin_user_id: id.to_string(),
            tenant_id: tenant_id.to_string(),
            is_platform_ops: tenant_kind == "platform"
                && matches!(role.as_str(), "super_admin" | "ops"),
        }
    };
    start(&state.cfg.redis_url);
    let pool = state.db.clone();
    Ok(ws.on_upgrade(move |socket| handle_socket(socket, identity, pool)))
}

async fn send_json(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    value: &Value,
) -> bool {
    let text = match serde_json::to_string(value) {
        Ok(s) => s,
        Err(_) => return true,
    };
    sender.send(Message::Text(text.into())).await.is_ok()
}

async fn handle_client_message(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    joined: &mut HashSet<String>,
    text: &str,
    pool: &PgPool,
    identity: &WsIdentity,
) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return true;
    };
    let action = value
        .get("event")
        .and_then(|v| v.as_str())
        .or_else(|| value.get("action").and_then(|v| v.as_str()))
        .or_else(|| value.get("type").and_then(|v| v.as_str()))
        .unwrap_or("");
    match action {
        "conversation:join" => {
            if let Some(cid) = value
                .get("conversationId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                let owned: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = $1::uuid AND tenant_id = $2::uuid)",
                )
                .bind(cid)
                .bind(&identity.tenant_id)
                .fetch_one(pool)
                .await
                .unwrap_or(false);
                if owned {
                    joined.insert(cid.to_string());
                }
                send_json(
                    sender,
                    &json!({
                        "event": "conversation:joined",
                        "payload": { "ok": owned, "conversationId": cid }
                    }),
                )
                .await
            } else {
                send_json(
                    sender,
                    &json!({ "event": "conversation:joined", "payload": { "ok": false } }),
                )
                .await
            }
        }
        "ping" => send_json(sender, &json!({ "event": "pong", "payload": {} })).await,
        _ => true,
    }
}

async fn forward_envelope(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    env: &RealtimeEnvelope,
    joined: &HashSet<String>,
    identity: &WsIdentity,
) -> bool {
    if !identity.may_receive(env) {
        return true;
    }
    match env.kind.as_str() {
        "conversation" => {
            let cid = env.conversation_id.clone().unwrap_or_default();
            let mut map = Map::new();
            map.insert("conversationId".into(), Value::String(cid.clone()));
            if let Value::Object(obj) = &env.payload {
                for (k, v) in obj {
                    map.insert(k.clone(), v.clone());
                }
            }
            let payload = Value::Object(map);
            if !send_json(
                sender,
                &json!({ "event": "conversation:updated", "payload": payload }),
            )
            .await
            {
                return false;
            }
            if joined.contains(&cid)
                && !send_json(
                    sender,
                    &json!({ "event": "message:new", "payload": payload }),
                )
                .await
            {
                return false;
            }
            true
        }
        "lead" => {
            send_json(
                sender,
                &json!({ "event": "lead:captured", "payload": env.payload }),
            )
            .await
        }
        "job" => {
            let jid = env.job_id.clone().unwrap_or_default();
            let mut map = Map::new();
            map.insert("jobId".into(), Value::String(jid));
            if let Value::Object(obj) = &env.payload {
                for (k, v) in obj {
                    map.insert(k.clone(), v.clone());
                }
            }
            send_json(
                sender,
                &json!({ "event": "job:updated", "payload": Value::Object(map) }),
            )
            .await
        }
        "billing" => {
            send_json(
                sender,
                &json!({ "event": "billing:updated", "payload": env.payload }),
            )
            .await
        }
        "platform" => {
            send_json(
                sender,
                &json!({ "event": "platform:event", "payload": env.payload }),
            )
            .await
        }
        _ => true,
    }
}

async fn handle_socket(socket: WebSocket, identity: WsIdentity, pool: PgPool) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = subscribe();
    let mut invalidate_rx = subscribe_invalidate();
    let mut joined: HashSet<String> = HashSet::new();
    if !send_json(&mut sender, &json!({ "event": "connected", "payload": {} })).await {
        return;
    }
    loop {
        tokio::select! {
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if !handle_client_message(&mut sender, &mut joined, text.as_str(), &pool, &identity).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
            outgoing = rx.recv() => {
                match outgoing {
                    Ok(env) => {
                        if !forward_envelope(&mut sender, &env, &joined, &identity).await {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            invalidation = invalidate_rx.recv() => {
                match invalidation {
                    Ok(uid) if uid == identity.admin_user_id => break,
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    let _ = sender.send(Message::Close(None)).await;
}
