//! Ports of /v1/copilot/suggest and /v1/analyze/conversation from
//! apps/ai-engine/app/main.py (task 3.4).

use crate::ai_chat::{py_str, py_truthy, scrub_pii};
use crate::ai_faq::extract_json_any;
use crate::ai_gateway::ProviderGateway;
use crate::ai_rag::hybrid_search_chunks;
use crate::ai_runtime::verify_internal_token;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use std::sync::Arc;

fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(val) if py_truthy(Some(val)) => py_str(val),
        _ => String::new(),
    }
}

fn py_get_str_default(obj: &Map<String, Value>, key: &str, default: &str) -> String {
    match obj.get(key) {
        Some(v) => py_str(v),
        None => default.to_string(),
    }
}

fn py_to_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub async fn copilot_suggest(
    gateway: &ProviderGateway,
    pool: &PgPool,
    tenant_id: &str,
    site_id: &str,
    history: &[Value],
) -> Value {
    let last_visitor = history
        .iter()
        .rev()
        .filter_map(|m| m.as_object())
        .find(|mo| mo.get("sender").and_then(|v| v.as_str()) == Some("visitor"))
        .map(|mo| py_get_str_default(mo, "content", ""))
        .unwrap_or_default();
    let query = if !last_visitor.is_empty() {
        last_visitor.clone()
    } else {
        "产品方案与售后支持".to_string()
    };
    let (chunks, _) = hybrid_search_chunks(
        gateway,
        pool,
        tenant_id,
        &query,
        Some(site_id),
        Some("authenticated"),
        3,
        true,
    )
    .await;
    let citations: Vec<Value> = chunks
        .iter()
        .map(|c| {
            json!({
                "title": format!("《{}》", c.get("sourceTitle").and_then(|v| v.as_str()).unwrap_or("")),
                "score": c.get("score").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let skip = history.len().saturating_sub(8);
    let hist_text = history[skip..]
        .iter()
        .filter_map(|m| m.as_object())
        .map(|mo| {
            format!(
                "{}: {}",
                py_get_str_default(mo, "sender", "unknown"),
                py_get_str_default(mo, "content", "")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let kb_text = chunks
        .iter()
        .map(|c| {
            format!(
                "- 《{}》: {}",
                c.get("sourceTitle").and_then(|v| v.as_str()).unwrap_or(""),
                c.get("content").and_then(|v| v.as_str()).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let messages = vec![
        json!({
            "role": "system",
            "content": "你是企业客服坐席 Copilot。请基于多轮会话和知识库参考，起草一段专业、礼貌、简洁、可直接发送给客户的中文回复（不超过 150 字）。"
        }),
        json!({
            "role": "user",
            "content": format!("近期对话：\n{hist_text}\n\n参考知识：\n{kb_text}")
        }),
    ];
    let llm_res = gateway
        .chat_completion(tenant_id, "agent_copilot", &messages, Some(site_id), false, None, None)
        .await;
    if let Some(res) = llm_res.as_ref() {
        if let Some(text) = res.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return json!({
                "suggestion": text,
                "citations": citations,
                "model": res.get("model").and_then(|v| v.as_str()).unwrap_or(""),
            });
        }
    }
    let suggestion: String = if ["账单", "超额", "减免", "退款"]
        .iter()
        .any(|k| last_visitor.contains(k))
    {
        "您好，已为您核实近期账单超额明细。针对首次异常触发情况，我可以立即为您提交减免审批，预计今天 18:00 前完成审核并原路冲抵，请问确认为您发起吗？".to_string()
    } else if ["私有化", "报价", "手机号", "电话"]
        .iter()
        .any(|k| last_visitor.contains(k))
    {
        "您好，我们支持独立私有化部署与多品牌多站点白标管理。已为您安排解决方案架构师在 15 分钟内致电沟通，我先同步一份《私有化部署架构与报价清单》供您提前审阅。".to_string()
    } else if !chunks.is_empty() {
        format!(
            "您好，已结合《{}》为您核对：{}… 如需我协助直接配置，请随时告诉我。",
            chunks[0].get("sourceTitle").and_then(|v| v.as_str()).unwrap_or(""),
            first_chars(chunks[0].get("content").and_then(|v| v.as_str()).unwrap_or(""), 95)
        )
    } else {
        "您好，我已经完整查看了您当前会话上下文，正在为您核对最新处理进度，确认后第一时间同步给您。".to_string()
    };
    json!({
        "suggestion": suggestion,
        "citations": citations,
        "model": "deterministic",
    })
}

pub async fn analyze_conversation(
    gateway: &ProviderGateway,
    tenant_id: &str,
    site_id: Option<&str>,
    site_name: &str,
    messages: &[Value],
) -> Value {
    let skip = messages.len().saturating_sub(30);
    let transcript = messages[skip..]
        .iter()
        .filter_map(|m| m.as_object())
        .filter(|mo| !py_truthy(mo.get("internalNote")))
        .map(|mo| {
            format!(
                "[{}] {}",
                py_get_str_default(mo, "senderType", "unknown"),
                scrub_pii(&py_get_str_default(mo, "content", ""))
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let system_prompt = concat!(
        "你是企业级客服质检与运营分析专家。请分析以下客服会话并严格返回 JSON 对象，字段如下：\n",
        "{\"summary\":\"不超过80字的结构化摘要\",\"intentCategory\":\"如 账单计费/产品咨询/技术接入/售后物流/投诉升级\",",
        "\"tags\":[\"标签1\",\"标签2\"],\"sentiment\":\"平和/满意/焦虑/急迫/高意向\",",
        "\"accuracyScore\":0-100数字,\"toneScore\":0-100数字,\"complianceScore\":0-100数字,",
        "\"resolved\":true/false,\"knowledgeGapTopic\":\"若知识库未覆盖或低置信度转人工则填写具体缺口主题，否则为null\",",
        "\"suggestedFaqQuestion\":\"若有缺口或高频疑问则给出脱敏后的标准FAQ问法，否则为null\",",
        "\"reasoning\":\"不超过100字的评分依据\"}"
    );
    let user_content = format!(
        "站点：{}\n会话记录：\n{}",
        site_name,
        if transcript.is_empty() {
            "（空会话）"
        } else {
            transcript.as_str()
        }
    );
    let llm_messages = vec![
        json!({"role": "system", "content": system_prompt}),
        json!({"role": "user", "content": user_content}),
    ];
    let llm_res = gateway
        .chat_completion(tenant_id, "auto_analysis", &llm_messages, site_id, true, None, None)
        .await;
    if let Some(res) = llm_res.as_ref() {
        if let Some(text) = res.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            let parsed = extract_json_any(text);
            if let Some(Value::Object(pobj)) = parsed {
                let summary = if py_truthy(pobj.get("summary")) {
                    py_str(pobj.get("summary").unwrap())
                } else {
                    format!("{site_name} 客户咨询会话")
                };
                let intent_category = if py_truthy(pobj.get("intentCategory")) {
                    py_str(pobj.get("intentCategory").unwrap())
                } else {
                    "综合咨询".to_string()
                };
                let tags = match pobj.get("tags") {
                    Some(Value::Array(a)) => Value::Array(a.clone()),
                    _ => json!([]),
                };
                let sentiment = if py_truthy(pobj.get("sentiment")) {
                    py_str(pobj.get("sentiment").unwrap())
                } else {
                    "平和".to_string()
                };
                let clamp_score = |key: &str, default: f64| -> f64 {
                    let v = match pobj.get(key) {
                        None => default,
                        Some(x) => py_to_f64(Some(x)).unwrap_or(default),
                    };
                    v.max(0.0).min(100.0)
                };
                let accuracy = clamp_score("accuracyScore", 88.0);
                let tone = clamp_score("toneScore", 92.0);
                let compliance = clamp_score("complianceScore", 95.0);
                let resolved = match pobj.get("resolved") {
                    None => true,
                    Some(v) => py_truthy(Some(v)),
                };
                let gap = match pobj.get("knowledgeGapTopic") {
                    Some(v) if py_truthy(Some(v)) => v.clone(),
                    _ => Value::Null,
                };
                let suggested = match pobj.get("suggestedFaqQuestion") {
                    Some(v) if py_truthy(Some(v)) => v.clone(),
                    _ => Value::Null,
                };
                let reasoning = if py_truthy(pobj.get("reasoning")) {
                    py_str(pobj.get("reasoning").unwrap())
                } else {
                    "由 AI 自动质检模型评估生成".to_string()
                };
                let model = res.get("model").and_then(|v| v.as_str()).unwrap_or("");
                return json!({
                    "summary": summary,
                    "intentCategory": intent_category,
                    "tags": tags,
                    "sentiment": sentiment,
                    "accuracyScore": accuracy,
                    "toneScore": tone,
                    "complianceScore": compliance,
                    "resolved": resolved,
                    "knowledgeGapTopic": gap,
                    "suggestedFaqQuestion": suggested,
                    "reasoning": reasoning,
                    "analysisMode": format!("ai:{model}"),
                });
            }
        }
    }

    let mut visitor_msgs: Vec<String> = Vec::new();
    for m in messages {
        let Some(mo) = m.as_object() else { continue };
        if mo.get("senderType").and_then(|v| v.as_str()) == Some("visitor") {
            visitor_msgs.push(py_get_str_default(mo, "content", ""));
        }
    }
    let first_q = if !visitor_msgs.is_empty() {
        scrub_pii(&visitor_msgs[0])
    } else {
        "客户咨询".to_string()
    };
    let joined = visitor_msgs.join(" ");
    let low_conf = messages.iter().filter_map(|m| m.as_object()).any(|mo| {
        if mo.get("senderType").and_then(|v| v.as_str()) != Some("ai") {
            return false;
        }
        match mo.get("confidence") {
            None | Some(Value::Null) => false,
            Some(v) => py_to_f64(Some(v)).map(|f| f < 0.72).unwrap_or(false),
        }
    });
    let had_handoff = messages.iter().filter_map(|m| m.as_object()).any(|mo| {
        let c = py_get_str_default(mo, "content", "");
        c.contains("转接") || c.contains("接管")
    });
    let (intent, tags): (&str, Vec<&str>) = if ["账单", "超额", "退款", "发票", "减免"]
        .iter()
        .any(|k| joined.contains(k))
    {
        ("账单与计费", vec!["账单核算", "费用减免"])
    } else if ["SDK", "React", "HMAC", "接口", "API", "接入"]
        .iter()
        .any(|k| joined.contains(k))
    {
        ("技术接入", vec!["多端嵌入", "接口开发"])
    } else if ["订单", "物流", "发货"].iter().any(|k| joined.contains(k)) {
        ("售后与物流", vec!["物流跟踪"])
    } else if ["私有化", "报价", "企业版", "演示"]
        .iter()
        .any(|k| joined.contains(k))
    {
        ("售前与报价", vec!["企业版咨询", "高意向"])
    } else {
        ("产品咨询", vec!["常规答疑"])
    };
    let gap_topic = if low_conf || had_handoff {
        Some(format!("{intent}：{}", first_chars(&first_q, 28)))
    } else {
        None
    };
    let suggested_q = gap_topic
        .as_ref()
        .map(|_| format!("如何处理「{}」？", first_chars(&first_q, 36)));
    json!({
        "summary": format!("访客在 {} 咨询「{}」，归类为{}。", site_name, first_chars(&first_q, 38), intent),
        "intentCategory": intent,
        "tags": tags,
        "sentiment": if had_handoff { "急迫" } else { "平和" },
        "accuracyScore": if low_conf { 78.0 } else { 91.5 },
        "toneScore": 94.0,
        "complianceScore": 98.0,
        "resolved": true,
        "knowledgeGapTopic": gap_topic,
        "suggestedFaqQuestion": suggested_q,
        "reasoning": "当前未绑定自动分析模型，已通过规则与置信度日志执行确定性基线质检（配置 AI API 后自动升级深度评估）。",
        "analysisMode": "deterministic-fallback",
    })
}

fn unprocessable(msg: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": msg})),
    )
        .into_response()
}

pub async fn copilot_suggest_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return unprocessable("Invalid request payload"),
    };
    let Some(obj) = v.as_object() else {
        return unprocessable("Invalid request payload");
    };
    let tenant_id = match obj.get("tenantId") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: tenantId"),
    };
    let site_id = match obj.get("siteId") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: siteId"),
    };
    let history = match obj.get("history") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let res = copilot_suggest(&state.ai, &state.db, &tenant_id, &site_id, &history).await;
    Json(res).into_response()
}

pub async fn analyze_conversation_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return unprocessable("Invalid request payload"),
    };
    let Some(obj) = v.as_object() else {
        return unprocessable("Invalid request payload");
    };
    let tenant_id = match obj.get("tenantId") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: tenantId"),
    };
    let site_id = match obj.get("siteId") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let site_name = match obj.get("siteName") {
        Some(Value::String(s)) => s.clone(),
        _ => "AIChat".to_string(),
    };
    let messages = match obj.get("messages") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let res = analyze_conversation(
        &state.ai,
        &tenant_id,
        site_id.as_deref(),
        &site_name,
        &messages,
    )
    .await;
    Json(res).into_response()
}
