//! Port of WidgetController.chatStream / chat and persistAiResult
//! (apps/api/src/modules/widget.controller.ts lines 587-658, 856-1077).

use crate::ai_gateway::ProviderGateway;
use crate::crypto::Crypto;
use crate::error::ApiError;
use crate::realtime;
use crate::site_origin::RequestInfo;
use crate::state::AppState;
use crate::util::{js_or, js_slice, js_string, js_truthy};
use crate::widget::{prepare_chat_session, validate_chat_input, ChatSession, SessionInput};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::header::{CACHE_CONTROL, CONNECTION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::net::SocketAddr;
use std::sync::Arc;

fn sse_event(name: &str, data: &Value) -> Bytes {
    let body = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
    Bytes::from(format!("event: {name}\ndata: {body}\n\n"))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn bad_payload_response() -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "message": "Invalid chat payload" }))).into_response()
}

pub(crate) fn prepare_error_response(err: ApiError) -> Response {
    let status = err.status_code();
    let message = match &err {
        ApiError::Coded { message, .. } => message.clone(),
        other => other.to_string(),
    };
    let mut obj = Map::new();
    obj.insert("message".into(), json!(message));
    if let ApiError::Coded { code, .. } = &err {
        obj.insert("code".into(), json!(code));
    }
    (status, Json(Value::Object(obj))).into_response()
}

/// Mirrors hasAdminBackstageAuth(req).
fn has_admin_backstage_auth(headers: &HeaderMap) -> bool {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if auth.trim().len() > 10 {
            return true;
        }
    }
    if let Some(cookie) = headers.get("cookie").and_then(|v| v.to_str().ok()) {
        let lower = cookie.to_lowercase();
        for key in ["smart_token=", "smart_session="] {
            if let Some(idx) = lower.find(key) {
                if idx == 0 || lower.as_bytes()[idx - 1] == b';' {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn build_ai_payload(session: &ChatSession, message: &str, current_url: Option<&str>) -> Value {
    let mut payload = json!({
        "tenantId": session.tenant_id,
        "siteId": session.site_id,
        "siteName": session.site_name,
        "conversationId": session.conversation_id,
        "message": message,
        "hmacVerified": session.hmac_verified,
        "history": session.history,
        "procedures": session.procedures,
        "policy": session.policy,
        "chatMode": session.chat_mode,
        "marketingConfig": session.marketing_config,
        "promptProfile": session.prompt_profile,
        "leadCaptured": session.lead_captured_before_turn,
        "detectedLeadNow": session.detected_now,
        "turnCount": session.turn_count,
    });
    if let Some(url) = current_url {
        payload["currentUrl"] = json!(url);
    }
    payload
}

pub struct PersistResult {
    pub message_id: String,
    pub next_status: String,
    pub final_lead_captured: bool,
    pub effective_show_lead_card: bool,
}

/// Mirrors WidgetController.persistAiResult().
pub async fn persist_ai_result(
    pool: &PgPool,
    tenant_id: &str,
    period_id: Option<&str>,
    conversation_id: &str,
    ai_result: &Value,
    already_lead_captured: bool,
    turn_count: i32,
    billable: bool,
    is_sandbox: bool,
) -> Result<PersistResult, sqlx::Error> {
    let final_lead_captured = already_lead_captured || js_truthy(ai_result.get("detectedLead"));
    let effective_show_lead_card =
        js_truthy(ai_result.get("showLeadCard")) && !final_lead_captured;

    let citations = ai_result
        .get("citations")
        .filter(|v| js_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let tool_calls = ai_result
        .get("toolCalls")
        .filter(|v| js_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let reply = js_or(ai_result.get("reply"), "");
    let confidence = ai_result.get("confidence").and_then(|v| v.as_f64());

    let row = sqlx::query(
        "INSERT INTO messages (
           conversation_id, sender_type, content, citations_json, tool_calls_json, confidence, lead_card_shown
         )
         VALUES ($1::uuid, 'ai', $2, $3::jsonb, $4::jsonb, $5, $6)
         RETURNING id",
    )
    .bind(conversation_id)
    .bind(&reply)
    .bind(citations.to_string())
    .bind(tool_calls.to_string())
    .bind(confidence)
    .bind(effective_show_lead_card)
    .fetch_one(pool)
    .await?;
    let message_id: uuid::Uuid = row.try_get("id")?;

    let next_status = if js_truthy(ai_result.get("handoff")) {
        "handoff_pending"
    } else {
        "ai_active"
    };

    if js_truthy(ai_result.get("handoffReason")) {
        let reason = js_string(ai_result.get("handoffReason"));
        sqlx::query(
            "INSERT INTO messages (conversation_id, sender_type, content, internal_note)
             VALUES ($1::uuid, 'system', $2, TRUE)",
        )
        .bind(conversation_id)
        .bind(reason)
        .execute(pool)
        .await?;
    }

    let sentiment = js_or(ai_result.get("sentiment"), "");
    let summary = js_or(ai_result.get("summary"), "");
    sqlx::query(
        "UPDATE conversations
         SET status = $1,
             ai_confidence_avg = $2,
             sentiment = $3,
             summary = $4,
             lead_captured = (lead_captured OR $5),
             ai_turn_count = ai_turn_count + 1,
             lead_card_shown_count = lead_card_shown_count + $6,
             lead_card_first_turn = CASE
               WHEN $7::boolean AND lead_card_first_turn IS NULL THEN $8
               ELSE lead_card_first_turn
             END,
             updated_at = NOW()
         WHERE id = $9::uuid",
    )
    .bind(next_status)
    .bind(confidence)
    .bind(&sentiment)
    .bind(&summary)
    .bind(final_lead_captured)
    .bind(if effective_show_lead_card { 1i32 } else { 0i32 })
    .bind(effective_show_lead_card)
    .bind(turn_count.max(1))
    .bind(conversation_id)
    .execute(pool)
    .await?;

    realtime::emit_conversation_updated(
        conversation_id,
        tenant_id,
        json!({
            "event": if js_truthy(ai_result.get("handoff")) { "handoff_pending" } else { "ai_reply" },
            "status": next_status,
            "leadCaptured": final_lead_captured,
        }),
    );

    crate::billing::record_usage(pool, tenant_id, period_id, conversation_id, billable, is_sandbox).await;

    Ok(PersistResult {
        message_id: message_id.to_string(),
        next_status: next_status.to_string(),
        final_lead_captured,
        effective_show_lead_card,
    })
}

/// Builds the stream-path `done` event payload (WidgetController.chatStream lines 1048-1075).
fn build_stream_done_event(
    session: &ChatSession,
    final_ai: &Value,
    persisted: &PersistResult,
    is_admin_preview: bool,
) -> Value {
    let mut out = Map::new();
    out.insert("conversationId".into(), json!(session.conversation_id));
    out.insert("syncToken".into(), json!(session.sync_token));
    out.insert("messageId".into(), json!(persisted.message_id));
    out.insert("status".into(), json!(persisted.next_status));
    out.insert("reply".into(), final_ai.get("reply").cloned().unwrap_or(json!("")));
    out.insert(
        "confidence".into(),
        final_ai.get("confidence").cloned().unwrap_or(json!(null)),
    );
    out.insert(
        "sentiment".into(),
        final_ai.get("sentiment").cloned().unwrap_or(json!(null)),
    );
    out.insert(
        "handoff".into(),
        final_ai.get("handoff").cloned().unwrap_or(json!(null)),
    );
    if is_admin_preview {
        if let Some(v) = final_ai.get("handoffReason") {
            out.insert("handoffReason".into(), v.clone());
        }
    } else {
        out.insert("handoffReason".into(), json!(null));
    }
    let citations = final_ai
        .get("citations")
        .filter(|v| js_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!([]));
    out.insert("citations".into(), citations);
    let tool_calls = if is_admin_preview {
        final_ai
            .get("toolCalls")
            .filter(|v| js_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!([]))
    } else {
        json!([])
    };
    out.insert("toolCalls".into(), tool_calls);
    if is_admin_preview {
        if let Some(v) = final_ai.get("engineMode") {
            out.insert("engineMode".into(), v.clone());
        }
    }
    let followups = final_ai
        .get("followups")
        .filter(|v| js_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!([]));
    out.insert("followups".into(), followups);
    out.insert("showLeadCard".into(), json!(persisted.effective_show_lead_card));
    out.insert("leadCaptured".into(), json!(persisted.final_lead_captured));
    let detected_lead = if js_truthy(final_ai.get("detectedLead")) {
        final_ai.get("detectedLead").cloned()
    } else if let Some(d) = &session.detected_now {
        Some(serde_json::to_value(d).unwrap_or(Value::Null))
    } else {
        None
    };
    out.insert("detectedLead".into(), detected_lead.unwrap_or(json!(null)));
    let persona_name = if js_truthy(final_ai.get("personaName")) {
        js_string(final_ai.get("personaName"))
    } else {
        session.marketing_config.persona_name.clone()
    };
    let persona_title = if js_truthy(final_ai.get("personaTitle")) {
        js_string(final_ai.get("personaTitle"))
    } else {
        session.marketing_config.persona_title.clone()
    };
    out.insert("personaName".into(), json!(persona_name));
    out.insert("personaTitle".into(), json!(persona_title));
    if is_admin_preview {
        let prompt_id = if js_truthy(final_ai.get("promptId")) {
            final_ai.get("promptId").cloned().unwrap_or(json!(null))
        } else {
            session
                .prompt_profile
                .as_ref()
                .map(|p| json!(p.id))
                .unwrap_or(json!(null))
        };
        let prompt_name = if js_truthy(final_ai.get("promptName")) {
            final_ai.get("promptName").cloned().unwrap_or(json!(null))
        } else {
            session
                .prompt_profile
                .as_ref()
                .map(|p| json!(p.name))
                .unwrap_or(json!(null))
        };
        let prompt_version = if js_truthy(final_ai.get("promptVersion")) {
            final_ai.get("promptVersion").cloned().unwrap_or(json!(null))
        } else {
            session
                .prompt_profile
                .as_ref()
                .map(|p| json!(p.version))
                .unwrap_or(json!(null))
        };
        let kb_hit_count = match final_ai.get("kbHitCount") {
            None | Some(Value::Null) => json!(0),
            Some(v) => v.clone(),
        };
        out.insert("promptId".into(), prompt_id);
        out.insert("promptName".into(), prompt_name);
        out.insert("promptVersion".into(), prompt_version);
        out.insert("kbHitCount".into(), kb_hit_count);
    }
    Value::Object(out)
}

pub(crate) async fn stream_producer(
    pool: PgPool,
    gateway: Arc<ProviderGateway>,
    session: ChatSession,
    message: String,
    current_url: Option<String>,
    is_admin_preview: bool,
    tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
) {
    // meta
    let meta = json!({
        "conversationId": session.conversation_id,
        "syncToken": session.sync_token,
        "leadCaptured": session.lead_captured,
        "personaName": session.marketing_config.persona_name,
        "personaTitle": session.marketing_config.persona_title,
    });
    if tx.send(sse_event("meta", &meta)).is_err() {
        return;
    }

    if session.conv_status == "human_active" {
        let _ = sqlx::query("UPDATE conversations SET updated_at = NOW() WHERE id = $1::uuid")
            .bind(&session.conversation_id)
            .execute(&pool)
            .await;
        realtime::emit_conversation_updated(&session.conversation_id, session.tenant_id.as_str(), json!({"event": "visitor_message"}));
        let text = format!(
            "您的补充消息已同步给正在跟进您的{}，请稍候片刻。",
            session.marketing_config.persona_title
        );
        let _ = tx.send(sse_event("delta", &json!({ "text": text })));
        let done = json!({
            "conversationId": session.conversation_id,
            "syncToken": session.sync_token,
            "status": "human_active",
            "reply": text,
            "citations": [],
            "toolCalls": [],
            "confidence": 1,
            "handoff": false,
            "followups": [],
            "showLeadCard": false,
            "leadCaptured": session.lead_captured,
        });
        let _ = tx.send(sse_event("done", &done));
        return;
    }

    let ai_payload = build_ai_payload(&session, &message, current_url.as_deref());
    let mut done_payload: Option<Value> = None;
    let mut streamed_text = String::new();
    if let Ok(req) = crate::ai_chat::ChatRequest::from_value(&ai_payload) {
        let mut emit = |event: &str, payload: &Value| {
            if event == "done" {
                done_payload = Some(payload.clone());
                return;
            }
            if event == "delta" {
                if let Some(t) = payload.get("text").and_then(|v| v.as_str()) {
                    streamed_text.push_str(t);
                }
            }
            let _ = tx.send(sse_event(event, payload));
        };
        crate::ai_chat::stream_chat(&gateway, &pool, &req, &mut emit).await;
    }

    let billable = done_payload
        .as_ref()
        .map(|v| {
            let m = v.get("engineMode").and_then(|x| x.as_str()).unwrap_or("");
            m.starts_with("llm(")
        })
        .unwrap_or(false);
    let final_ai = match done_payload {
        Some(v) => v,
        None => {
            let reply_text = if streamed_text.is_empty() {
                format!(
                    "您好，我已收到您的问题，正在为您安排{}跟进。",
                    session.marketing_config.persona_title
                )
            } else {
                streamed_text.clone()
            };
            let detected = session
                .detected_now
                .as_ref()
                .map(|d| serde_json::to_value(d).unwrap_or(Value::Null))
                .unwrap_or(Value::Null);
            json!({
                "reply": reply_text,
                "confidence": 0.78,
                "sentiment": "平和",
                "handoff": false,
                "handoffReason": null,
                "summary": format!("访客在 {} 咨询：{}", session.site_name, js_slice(&message, 48)),
                "copilotSuggestion": "请结合上下文继续跟进。",
                "citations": [],
                "toolCalls": [],
                "engineMode": "stream-partial",
                "followups": [],
                "showLeadCard": false,
                "detectedLead": detected,
            })
        }
    };

    match persist_ai_result(
        &pool,
        session.tenant_id.as_str(),
        session.period_id.as_deref(),
        &session.conversation_id,
        &final_ai,
        session.lead_captured,
        session.turn_count,
        billable,
        session.is_sandbox,
    )
    .await
    {
        Ok(p) => {
            let done = build_stream_done_event(&session, &final_ai, &p, is_admin_preview);
            let _ = tx.send(sse_event("done", &done));
        }
        Err(err) => tracing::error!(%err, "persist ai result failed"),
    }
}

/// POST /api/v1/widget/chat/stream
pub async fn chat_stream_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw_input: SessionInput = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return bad_payload_response(),
    };
    let input = match validate_chat_input(raw_input) {
        Ok(i) => i,
        Err(_) => return bad_payload_response(),
    };

    let req_info = RequestInfo::from_headers(&headers, Some(peer.ip().to_string()));
    let cfg = state.cfg.clone();
    let crypto = Crypto::new(
        cfg.master_key,
        &cfg.jwt_secret,
        &Crypto::resolve_sync_secret(&cfg.jwt_secret),
    );
    let Some(mut redis) = state.redis.clone() else {
        return ApiError::Internal("redis unavailable".into()).into_response();
    };

    let session = match prepare_chat_session(
        &state.db,
        &mut redis,
        &crypto,
        &input,
        &req_info,
        &state.ai,
        false,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => return prepare_error_response(err),
    };

    let is_admin_preview = has_admin_backstage_auth(&headers);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let pool = state.db.clone();
    let gateway = state.ai.clone();
    let session2 = session.clone();
    let message = input.raw.message.clone();
    let current_url = input.raw.current_url.clone();

    tokio::spawn(async move {
        stream_producer(pool, gateway, session2, message, current_url, is_admin_preview, tx).await;
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|bytes| (Ok::<Bytes, std::convert::Infallible>(bytes), rx))
    });
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
    h.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

// ---------------------------------------------------------------------------
// Sandbox preview endpoints (authenticated console preview; never billed)
// ---------------------------------------------------------------------------

async fn sandbox_authorize(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    peer: &SocketAddr,
    site_key: &str,
) -> Result<crate::auth::Actor, ApiError> {
    let ip = crate::auth::client_ip(headers, peer);
    let actor = crate::auth::require_auth(state, headers, &["read"], &ip).await?;
    let loaded = crate::widget::load_site_by_key(&state.db, site_key).await?;
    if loaded.site.tenant_id.to_string() != actor.tenant_id {
        return Err(ApiError::NotFound("Site not found".into()));
    }
    Ok(actor)
}

/// POST /api/v1/sandbox/chat/stream
pub async fn sandbox_chat_stream_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw_input: SessionInput = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return bad_payload_response(),
    };
    let input = match validate_chat_input(raw_input) {
        Ok(i) => i,
        Err(_) => return bad_payload_response(),
    };
    if let Err(err) = sandbox_authorize(&state, &headers, &peer, &input.raw.site_key).await {
        return prepare_error_response(err);
    }
    let req_info = RequestInfo::from_headers(&headers, Some(peer.ip().to_string()));
    let cfg = state.cfg.clone();
    let crypto = Crypto::new(
        cfg.master_key,
        &cfg.jwt_secret,
        &Crypto::resolve_sync_secret(&cfg.jwt_secret),
    );
    let Some(mut redis) = state.redis.clone() else {
        return ApiError::Internal("redis unavailable".into()).into_response();
    };
    let session = match prepare_chat_session(
        &state.db,
        &mut redis,
        &crypto,
        &input,
        &req_info,
        &state.ai,
        true,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => return prepare_error_response(err),
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let pool = state.db.clone();
    let gateway = state.ai.clone();
    let session2 = session.clone();
    let message = input.raw.message.clone();
    let current_url = input.raw.current_url.clone();
    tokio::spawn(async move {
        stream_producer(pool, gateway, session2, message, current_url, true, tx).await;
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|bytes| (Ok::<Bytes, std::convert::Infallible>(bytes), rx))
    });
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
    h.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

/// POST /api/v1/sandbox/chat (non-stream preview)
pub async fn sandbox_chat_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let raw_input: SessionInput = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("Invalid chat payload".into()))?;
    let input = validate_chat_input(raw_input)
        .map_err(|_| ApiError::BadRequest("Invalid chat payload".into()))?;
    sandbox_authorize(&state, &headers, &peer, &input.raw.site_key).await?;
    let req_info = RequestInfo::from_headers(&headers, Some(peer.ip().to_string()));
    let cfg = state.cfg.clone();
    let crypto = Crypto::new(
        cfg.master_key,
        &cfg.jwt_secret,
        &Crypto::resolve_sync_secret(&cfg.jwt_secret),
    );
    let Some(mut redis) = state.redis.clone() else {
        return Err(ApiError::Internal("redis unavailable".into()));
    };
    let session = prepare_chat_session(
        &state.db,
        &mut redis,
        &crypto,
        &input,
        &req_info,
        &state.ai,
        true,
    )
    .await?;
    let payload = build_ai_payload(&session, &input.raw.message, input.raw.current_url.as_deref());
    let req = crate::ai_chat::ChatRequest::from_value(&payload).map_err(ApiError::Internal)?;
    let ai_result = crate::ai_chat::respond_chat(&state.ai, &state.db, &req).await;
    let engine_mode = ai_result.get("engineMode").and_then(|v| v.as_str()).unwrap_or("");
    let billable = engine_mode.starts_with("llm(");
    let persisted = persist_ai_result(
        &state.db,
        &session.tenant_id,
        None,
        &session.conversation_id,
        &ai_result,
        session.lead_captured,
        session.turn_count,
        billable,
        true,
    )
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut out = Map::new();
    out.insert("conversationId".into(), json!(session.conversation_id));
    out.insert("syncToken".into(), json!(session.sync_token));
    out.insert("messageId".into(), json!(persisted.message_id));
    out.insert("status".into(), json!(persisted.next_status));
    out.insert("reply".into(), ai_result.get("reply").cloned().unwrap_or_else(|| json!("")));
    out.insert("confidence".into(), ai_result.get("confidence").cloned().unwrap_or(Value::Null));
    out.insert("sentiment".into(), ai_result.get("sentiment").cloned().unwrap_or(Value::Null));
    out.insert("handoff".into(), ai_result.get("handoff").cloned().unwrap_or(Value::Null));
    out.insert("handoffReason".into(), ai_result.get("handoffReason").cloned().unwrap_or(Value::Null));
    out.insert("citations".into(), ai_result.get("citations").cloned().unwrap_or_else(|| json!([])));
    out.insert("toolCalls".into(), ai_result.get("toolCalls").cloned().unwrap_or_else(|| json!([])));
    out.insert("followups".into(), ai_result.get("followups").cloned().unwrap_or_else(|| json!([])));
    out.insert("showLeadCard".into(), json!(persisted.effective_show_lead_card));
    out.insert("leadCaptured".into(), json!(persisted.final_lead_captured));
    out.insert("engineMode".into(), json!(engine_mode));
    out.insert(
        "personaName".into(),
        ai_result
            .get("personaName")
            .cloned()
            .unwrap_or_else(|| json!(session.marketing_config.persona_name)),
    );
    out.insert(
        "personaTitle".into(),
        ai_result
            .get("personaTitle")
            .cloned()
            .unwrap_or_else(|| json!(session.marketing_config.persona_title)),
    );
    if let Some(p) = &session.prompt_profile {
        out.insert("promptId".into(), json!(p.id));
        out.insert("promptName".into(), json!(p.name));
        out.insert("promptVersion".into(), json!(p.version));
    }
    out.insert(
        "kbHitCount".into(),
        ai_result.get("kbHitCount").cloned().unwrap_or(json!(0)),
    );
    Ok(Json(Value::Object(out)))
}
