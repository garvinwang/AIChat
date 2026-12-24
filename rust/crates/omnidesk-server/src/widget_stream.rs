//! Port of WidgetController.chatStream / chat and persistAiResult
//! (apps/api/src/modules/widget.controller.ts lines 587-658, 856-1077).

use crate::ai_client;
use crate::config::Config;
use crate::crypto::Crypto;
use crate::error::ApiError;
use crate::migrate::DEFAULT_TENANT_ID;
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
use std::time::Duration;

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

fn prepare_error_response(err: ApiError) -> Response {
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
        for key in ["omnidesk_token=", "omnidesk_session="] {
            if let Some(idx) = lower.find(key) {
                if idx == 0 || lower.as_bytes()[idx - 1] == b';' {
                    return true;
                }
            }
        }
    }
    false
}

fn build_ai_payload(session: &ChatSession, message: &str, current_url: Option<&str>) -> Value {
    let mut payload = json!({
        "tenantId": DEFAULT_TENANT_ID,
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
    conversation_id: &str,
    ai_result: &Value,
    already_lead_captured: bool,
    turn_count: i32,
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
        json!({
            "event": if js_truthy(ai_result.get("handoff")) { "handoff_pending" } else { "ai_reply" },
            "status": next_status,
            "leadCaptured": final_lead_captured,
        }),
    );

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

async fn stream_producer(
    pool: PgPool,
    http: reqwest::Client,
    cfg: Config,
    session: ChatSession,
    message: String,
    current_url: Option<String>,
    is_admin_preview: bool,
    tx: tokio::sync::mpsc::Sender<Bytes>,
) {
    // meta
    let meta = json!({
        "conversationId": session.conversation_id,
        "syncToken": session.sync_token,
        "leadCaptured": session.lead_captured,
        "personaName": session.marketing_config.persona_name,
        "personaTitle": session.marketing_config.persona_title,
    });
    if tx.send(sse_event("meta", &meta)).await.is_err() {
        return;
    }

    if session.conv_status == "human_active" {
        let _ = sqlx::query("UPDATE conversations SET updated_at = NOW() WHERE id = $1::uuid")
            .bind(&session.conversation_id)
            .execute(&pool)
            .await;
        realtime::emit_conversation_updated(&session.conversation_id, json!({"event": "visitor_message"}));
        let text = format!(
            "您的补充消息已同步给正在跟进您的{}，请稍候片刻。",
            session.marketing_config.persona_title
        );
        let _ = tx.send(sse_event("delta", &json!({ "text": text }))).await;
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
        let _ = tx.send(sse_event("done", &done)).await;
        return;
    }

    let ai_payload = build_ai_payload(&session, &message, current_url.as_deref());
    let upstream =
        ai_client::stream_reply(&http, &cfg.ai_engine_url, &cfg.internal_api_token, &ai_payload)
            .await;

    let Some(upstream) = upstream else {
        // Fallback: non-streaming generateReply (with its own api-fallback).
        let fallback = ai_client::generate_reply(
            &http,
            &cfg.ai_engine_url,
            &cfg.internal_api_token,
            &ai_payload,
            &session,
            &message,
        )
        .await;
        let reply_text = js_or(fallback.get("reply"), "");
        let _ = tx
            .send(sse_event("delta", &json!({ "text": reply_text })))
            .await;
        match persist_ai_result(
            &pool,
            &session.conversation_id,
            &fallback,
            session.lead_captured,
            session.turn_count,
        )
        .await
        {
            Ok(p) => {
                let mut done_map = fallback.as_object().cloned().unwrap_or_default();
                done_map.insert("conversationId".into(), json!(session.conversation_id));
                done_map.insert("syncToken".into(), json!(session.sync_token));
                done_map.insert("messageId".into(), json!(p.message_id));
                done_map.insert("status".into(), json!(p.next_status));
                done_map.insert(
                    "showLeadCard".into(),
                    json!(js_truthy(fallback.get("showLeadCard")) && !p.final_lead_captured),
                );
                done_map.insert("leadCaptured".into(), json!(p.final_lead_captured));
                let _ = tx
                    .send(sse_event("done", &Value::Object(done_map)))
                    .await;
            }
            Err(err) => tracing::error!(%err, "persist fallback ai result failed"),
        }
        return;
    };

    // Stream upstream SSE events through.
    let mut body_stream = upstream.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut done_payload: Option<Value> = None;
    let mut streamed_text = String::new();

    while let Some(chunk) = body_stream.next().await {
        let Ok(bytes) = chunk else {
            break;
        };
        buf.extend_from_slice(&bytes);
        while let Some(pos) = find_subslice(&buf, b"\n\n") {
            let block_bytes: Vec<u8> = buf[..pos].to_vec();
            buf.drain(..pos + 2);
            let raw_block = String::from_utf8_lossy(&block_bytes);
            let raw_block = raw_block.trim();
            if raw_block.is_empty() {
                continue;
            }
            let mut ev_name = "message".to_string();
            let mut data_lines: Vec<String> = Vec::new();
            for line in raw_block.split('\n') {
                if let Some(rest) = line.strip_prefix("event:") {
                    ev_name = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.trim().to_string());
                }
            }
            let raw_data = data_lines.join("\n");
            if raw_data.is_empty() {
                continue;
            }
            let Ok(parsed_data) = serde_json::from_str::<Value>(&raw_data) else {
                continue;
            };
            if ev_name == "status" {
                let _ = tx.send(sse_event("status", &parsed_data)).await;
            } else if ev_name == "delta" {
                let chunk_text = if js_truthy(parsed_data.get("text")) {
                    js_string(parsed_data.get("text"))
                } else {
                    String::new()
                };
                if !chunk_text.is_empty() {
                    streamed_text.push_str(&chunk_text);
                    let _ = tx
                        .send(sse_event("delta", &json!({ "text": chunk_text })))
                        .await;
                }
            } else if ev_name == "done" {
                done_payload = Some(parsed_data);
            }
        }
    }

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
        &session.conversation_id,
        &final_ai,
        session.lead_captured,
        session.turn_count,
    )
    .await
    {
        Ok(p) => {
            let done = build_stream_done_event(&session, &final_ai, &p, is_admin_preview);
            let _ = tx.send(sse_event("done", &done)).await;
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
        &state.http,
        &cfg.ai_engine_url,
        &cfg.internal_api_token,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => return prepare_error_response(err),
    };

    let is_admin_preview = has_admin_backstage_auth(&headers);
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(64);
    let pool = state.db.clone();
    let http = state.http.clone();
    let cfg2 = cfg.clone();
    let session2 = session.clone();
    let message = input.raw.message.clone();
    let current_url = input.raw.current_url.clone();

    tokio::spawn(async move {
        stream_producer(pool, http, cfg2, session2, message, current_url, is_admin_preview, tx).await;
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

// Keep Duration import referenced (timeouts live in ai_client).
#[allow(dead_code)]
fn _duration_keepalive() -> Duration {
    Duration::from_secs(1)
}
