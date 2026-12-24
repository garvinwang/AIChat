//! Port of the parts of apps/api/src/infra/ai-client.service.ts used by P1
//! (streamReply / generateReply + fallback payload).

use crate::util::js_slice;
use crate::widget::ChatSession;
use serde_json::{json, Value};
use std::time::Duration;

pub async fn stream_reply(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    payload: &Value,
) -> Option<reqwest::Response> {
    let res = http
        .post(format!("{base_url}/v1/chat/stream"))
        .header("Content-Type", "application/json")
        .header("X-Internal-Token", token)
        .timeout(Duration::from_millis(45000))
        .json(payload)
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => Some(r),
        _ => None,
    }
}

pub async fn generate_reply(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    payload: &Value,
    session: &ChatSession,
    message: &str,
) -> Value {
    let res = http
        .post(format!("{base_url}/v1/chat/respond"))
        .header("Content-Type", "application/json")
        .header("X-Internal-Token", token)
        .timeout(Duration::from_millis(30000))
        .json(payload)
        .send()
        .await;
    if let Ok(resp) = res {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>().await {
                if v.is_object() {
                    return v;
                }
            }
        }
    }
    api_fallback(session, message)
}

/// Mirrors the catch-block fallback object returned by AiClientService.generateReply().
fn api_fallback(session: &ChatSession, message: &str) -> Value {
    let lead_captured = session.lead_captured_before_turn;
    json!({
        "reply": "您好，我已经收到您的问题了！当前顾问正在为您接入处理，您也可以先留下手机号或补充一下具体情况，我们马上为您跟进解答。",
        "confidence": 0.6,
        "sentiment": "平和",
        "handoff": true,
        "handoffReason": "AI 引擎临时降级兜底，已自动转接人工坐席",
        "summary": format!("访客在 {} 提问：{}", session.site_name, js_slice(message, 60)),
        "copilotSuggestion": "您好，已看到您刚才的问题，我现在为您直接核实处理。",
        "citations": [],
        "toolCalls": [],
        "engineMode": "api-fallback",
        "followups": ["预约专属顾问免费沟通", "了解一下核心服务流程"],
        "showLeadCard": session.chat_mode != "service" && !lead_captured,
        "detectedLead": null
    })
}

/// Port of AiClientService.cleanLead(): POST Python /v1/leads/clean (25s timeout).
/// Returns None on transport/HTTP/parse error so the caller can use the local fallback.
pub async fn clean_lead(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    payload: &Value,
) -> Option<Value> {
    let res = http
        .post(format!("{base_url}/v1/leads/clean"))
        .header("Content-Type", "application/json")
        .header("X-Internal-Token", token)
        .timeout(Duration::from_millis(25000))
        .json(payload)
        .send()
        .await;
    match res {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(v) if v.is_object() => Some(v),
            _ => None,
        },
        _ => None,
    }
}

/// Port of AiClientService.hybridSearch(): POST Python /v1/rag/search (15s timeout).
pub async fn hybrid_search(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    payload: &Value,
) -> Option<Value> {
    let res = http
        .post(format!("{base_url}/v1/rag/search"))
        .header("Content-Type", "application/json")
        .header("X-Internal-Token", token)
        .timeout(Duration::from_millis(15000))
        .json(payload)
        .send()
        .await;
    match res {
        Ok(resp) if resp.status().is_success() => resp.json::<Value>().await.ok(),
        _ => None,
    }
}
