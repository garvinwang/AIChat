//! Verification helper: runs prepare_chat_session from JSON on stdin and prints
//! the resulting session (or error) as JSON. Used by parity tests against the
//! existing Node WidgetController.

use crate::config::Config;
use crate::crypto::Crypto;
use crate::db;
use crate::redis_client;
use crate::site_origin::RequestInfo;
use crate::widget::{prepare_chat_session, validate_chat_input, SessionInput};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;

/// Consumes a handoff ticket from stdin JSON `{"token": "...", "siteKey": "..."}`
/// using the same Redis as the Node side (cross-language ticket interop checks).
pub async fn run_ticket_consume() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = Config::from_env()?;
    let mut redis = redis_client::create_manager(&cfg.redis_url).await?;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let parsed: Value = serde_json::from_str(&buf)?;
    let token = parsed.get("token").and_then(|v| v.as_str());
    let site_key = parsed.get("siteKey").and_then(|v| v.as_str()).unwrap_or("");
    let payload = crate::chat_page::consume_handoff_ticket(&mut redis, token, site_key).await;
    println!("{}", json!({ "payload": payload }));
    Ok(())
}

pub async fn run_session_parity() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = Config::from_env()?;
    let pool = db::create_pool(&cfg.database_url)?;
    let mut redis = redis_client::create_manager(&cfg.redis_url).await?;
    let sync_secret = Crypto::resolve_sync_secret(&cfg.jwt_secret);
    let crypto = Crypto::new(cfg.master_key, &cfg.jwt_secret, &sync_secret);

    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let parsed: Value = serde_json::from_str(&buf)?;

    let session_val = parsed.get("session").cloned().unwrap_or(Value::Null);
    let req_val = parsed.get("request").cloned().unwrap_or(Value::Null);
    let req_info = RequestInfo {
        origin: req_val.get("origin").and_then(|v| v.as_str()).map(|s| s.to_string()),
        referer: req_val.get("referer").and_then(|v| v.as_str()).map(|s| s.to_string()),
        host: req_val.get("host").and_then(|v| v.as_str()).map(|s| s.to_string()),
        x_forwarded_host: req_val
            .get("xForwardedHost")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        x_forwarded_for: req_val
            .get("xForwardedFor")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        remote_ip: req_val.get("remoteIp").and_then(|v| v.as_str()).map(|s| s.to_string()),
    };

    let raw: SessionInput = serde_json::from_value(session_val)?;
    let input = match validate_chat_input(raw) {
        Ok(i) => i,
        Err(err) => {
            println!(
                "{}",
                json!({
                    "error": {
                        "statusCode": err.status_code().as_u16(),
                        "message": err.to_string()
                    }
                })
            );
            return Ok(());
        }
    };

    let http = reqwest::Client::new();
    let resolver = Arc::new(crate::ai_gateway::RuntimeResolver::from_config(pool.clone(), &cfg));
    let ai = Arc::new(crate::ai_gateway::ProviderGateway::new(
        resolver,
        pool.clone(),
        http,
    ));
    match prepare_chat_session(
        &pool,
        &mut redis,
        &crypto,
        &input,
        &req_info,
        &ai,
        false,
    )
    .await
    {
        Ok(session) => println!("{}", json!({ "ok": session })),
        Err(err) => println!(
            "{}",
            json!({
                "error": {
                    "statusCode": err.status_code().as_u16(),
                    "message": err.to_string()
                }
            })
        ),
    }

    pool.close().await;
    Ok(())
}

/// Task 3.1 verification helper: executes one or more AI gateway actions read as JSON
/// from stdin against the real RuntimeResolver/ProviderGateway and prints the results.
pub async fn run_gateway_probe() -> Result<(), Box<dyn std::error::Error>> {
    use crate::ai_gateway::{ProviderGateway, RuntimeResolver, StreamEvent};
    use crate::tenant::platform_tenant_id;
    use std::sync::Arc;

    let cfg = Config::from_env()?;
    let pool = db::create_pool(&cfg.database_url)?;
    let resolver = Arc::new(RuntimeResolver::from_config(pool.clone(), &cfg));
    let gateway = ProviderGateway::new(resolver.clone(), pool.clone(), reqwest::Client::new());

    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let parsed: Value = serde_json::from_str(&buf)?;
    let is_batch = parsed.is_array();
    let actions: Vec<Value> = if let Some(arr) = parsed.as_array() {
        arr.clone()
    } else {
        vec![parsed]
    };

    let mut results: Vec<Value> = Vec::new();
    for a in &actions {
        let action = a.get("action").and_then(|v| v.as_str()).unwrap_or("");
        let tenant = a
            .get("tenantId")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| platform_tenant_id());
        let site_id = a.get("siteId").and_then(|v| v.as_str());
        let res: Value = match action {
            "chat_completion" => {
                let scene = a
                    .get("scene")
                    .and_then(|v| v.as_str())
                    .unwrap_or("chat_reply");
                let messages = a
                    .get("messages")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let json_mode = a.get("jsonMode").and_then(|v| v.as_bool()).unwrap_or(false);
                let temp = a.get("temperatureOverride").and_then(|v| v.as_f64());
                let max_tok = a.get("maxTokensOverride").and_then(|v| v.as_i64());
                gateway
                    .chat_completion(
                        tenant, scene, &messages, site_id, json_mode, temp, max_tok,
                    )
                    .await
                    .unwrap_or(Value::Null)
            }
            "chat_stream" => {
                let scene = a
                    .get("scene")
                    .and_then(|v| v.as_str())
                    .unwrap_or("chat_reply");
                let messages = a
                    .get("messages")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let temp = a.get("temperatureOverride").and_then(|v| v.as_f64());
                let max_tok = a.get("maxTokensOverride").and_then(|v| v.as_i64());
                let mut events: Vec<Value> = Vec::new();
                let mut emit = |ev: StreamEvent| events.push(ev.to_json());
                gateway
                    .chat_completion_stream(
                        tenant, scene, &messages, site_id, temp, max_tok, &mut emit,
                    )
                    .await;
                Value::Array(events)
            }
            "embed" => {
                let texts: Vec<String> = a
                    .get("texts")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                gateway
                    .embed_texts(tenant, &texts, site_id)
                    .await
                    .unwrap_or(Value::Null)
            }
            "rerank" => {
                let query = a.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let docs: Vec<String> = a
                    .get("documents")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                let top_n = a.get("topN").and_then(|v| v.as_i64()).unwrap_or(5);
                match gateway.rerank(tenant, query, &docs, top_n, site_id).await {
                    Some(list) => Value::Array(
                        list.iter()
                            .map(|(i, s)| json!([i, s]))
                            .collect::<Vec<_>>(),
                    ),
                    None => Value::Null,
                }
            }
            "test_provider" => {
                let pid = a
                    .get("providerId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let tm = a.get("testModel").and_then(|v| v.as_str());
                gateway.test_provider(tenant, pid, tm).await
            }
            "fetch_models" => {
                let pid = a
                    .get("providerId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                gateway.fetch_models(tenant, pid).await
            }
            "test_embedding" => {
                let pid = a.get("providerId").and_then(|v| v.as_str());
                let model = a.get("model").and_then(|v| v.as_str());
                gateway
                    .test_embedding(tenant, pid, model, site_id)
                    .await
            }
            "invalidate" => {
                resolver.invalidate(a.get("tenantId").and_then(|v| v.as_str()));
                json!({"ok": true})
            }
            "resolve_chat_attempts" => {
                let scene = a
                    .get("scene")
                    .and_then(|v| v.as_str())
                    .unwrap_or("chat_reply");
                let (route, attempts) =
                    resolver.resolve_chat_attempts(tenant, scene, site_id).await;
                let route_json = json!({
                    "scene": route.scene,
                    "siteId": route.site_id,
                    "enabled": route.enabled,
                    "temperature": route.temperature,
                    "maxTokens": route.max_tokens,
                    "timeoutMs": route.timeout_ms,
                    "dailyTokenLimit": route.daily_token_limit,
                    "primaryProviderId": route.primary_provider.as_ref().map(|p| p.id.clone()),
                    "primaryProviderName": route.primary_provider.as_ref().map(|p| p.name.clone()),
                    "primaryModel": route.primary_model,
                    "fallbackModel": route.fallback_model,
                });
                let atts: Vec<Value> = attempts
                    .iter()
                    .map(|at| {
                        json!({
                            "providerId": at.provider.id,
                            "providerName": at.provider.name,
                            "providerType": at.provider.provider_type,
                            "model": at.model,
                            "fallback": at.is_fallback,
                        })
                    })
                    .collect();
                json!({"route": route_json, "attempts": atts})
            }
            "active_chat" => resolver.get_active_chat_runtime(tenant, site_id).await,
            "active_embedding" => resolver.get_active_embedding_runtime(tenant, site_id).await,
            "ai_health" => {
                crate::ai_runtime::ai_health_value(&gateway, &pool).await
            }
            "doc_parse" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                let filename = rv.get("filename").and_then(|v| v.as_str()).unwrap_or("");
                let b64 = rv.get("contentBase64").and_then(|v| v.as_str()).unwrap_or("");
                let strategy = rv.get("strategy").and_then(|v| v.as_str()).unwrap_or("heading_paragraph");
                let max_len = rv.get("maxLen").and_then(|v| v.as_i64()).unwrap_or(460);
                let overlap = rv.get("overlap").and_then(|v| v.as_i64()).unwrap_or(60);
                let delimiter = rv.get("delimiter").and_then(|v| v.as_str()).unwrap_or("\n\n");
                match crate::documents::parse_document_bytes(filename, b64) {
                    Ok(text) => {
                        let chunks = crate::documents::split_programmatic_chunks(&text, strategy, max_len, overlap, delimiter);
                        json!({"text": text, "chunks": chunks})
                    }
                    Err(err) => json!({"error": {"statusCode": 400, "detail": format!("文档解析失败：{}", err.chars().take(200).collect::<String>())}}),
                }
            }
            "doc_chunk" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                let tenant = rv.get("tenantId").and_then(|v| v.as_str()).unwrap_or("");
                let site = rv.get("siteId").and_then(|v| v.as_str());
                let text = rv.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let mode = rv.get("mode").and_then(|v| v.as_str()).unwrap_or("program");
                let strategy = rv.get("strategy").and_then(|v| v.as_str()).unwrap_or("heading_paragraph");
                let max_len = rv.get("maxLen").and_then(|v| v.as_i64()).unwrap_or(460);
                let min_len = rv.get("minLen").and_then(|v| v.as_i64()).unwrap_or(80);
                let overlap = rv.get("overlap").and_then(|v| v.as_i64()).unwrap_or(60);
                let delimiter = rv.get("delimiter").and_then(|v| v.as_str()).unwrap_or("\n\n");
                let sem = rv.get("semanticThreshold").and_then(|v| v.as_f64()).unwrap_or(0.72);
                if mode == "none" {
                    let chunks = crate::documents::split_programmatic_chunks(text, "none", 460, 60, "\n\n");
                    json!({"ok": true, "configured": true, "mode": "none", "chunks": chunks})
                } else if mode == "model" {
                    let res = crate::documents::split_model_semantic_chunks(&gateway, tenant, text, site, max_len, min_len, sem).await;
                    let mut out = serde_json::Map::new();
                    out.insert("mode".into(), json!("model"));
                    if let Value::Object(m) = res { for (k, v) in m { out.insert(k, v); } }
                    Value::Object(out)
                } else {
                    let chunks = crate::documents::split_programmatic_chunks(text, strategy, max_len, overlap, delimiter);
                    json!({"ok": true, "configured": true, "mode": "program", "chunks": chunks})
                }
            }
            "lead_clean" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                match crate::ai_lead_cleaner::LeadCleanRequest::from_value(&rv) {
                    Err(msg) => json!({"error": msg}),
                    Ok(req) => crate::ai_lead_cleaner::clean_lead_structured(&req, &gateway).await,
                }
            }
            "faq_analyze" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                match crate::ai_faq::FaqAnalyzeRequest::from_value(&rv) {
                    Err(msg) => json!({"error": msg}),
                    Ok(req) => crate::ai_faq::analyze_for_faq(&req, &gateway, &pool).await,
                }
            }
            "faq_generate" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                let tenant = rv.get("tenantId").and_then(|v| v.as_str()).unwrap_or("");
                let title = rv.get("sourceTitle").and_then(|v| v.as_str()).unwrap_or("");
                let chunks: Vec<String> = rv
                    .get("chunks")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                let count = rv.get("count").and_then(|v| v.as_i64()).unwrap_or(8);
                crate::ai_faq::generate_faq_from_source(&gateway, &pool, tenant, title, &chunks, count).await
            }
            "faq_mine" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                let tenant = rv.get("tenantId").and_then(|v| v.as_str()).unwrap_or("");
                let transcripts = rv
                    .get("transcripts")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let max_items = rv.get("maxItems").and_then(|v| v.as_i64()).unwrap_or(10);
                crate::ai_faq::mine_faq_from_conversations(&gateway, &pool, tenant, &transcripts, max_items).await
            }
            "copilot_suggest" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                let tenant = rv.get("tenantId").and_then(|v| v.as_str()).unwrap_or("");
                let site = rv.get("siteId").and_then(|v| v.as_str()).unwrap_or("");
                let history = rv
                    .get("history")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                crate::ai_tools::copilot_suggest(&gateway, &pool, tenant, site, &history).await
            }
            "analyze_conversation" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                let tenant = rv.get("tenantId").and_then(|v| v.as_str()).unwrap_or("");
                let site = rv.get("siteId").and_then(|v| v.as_str());
                let site_name = rv.get("siteName").and_then(|v| v.as_str()).unwrap_or("AIChat");
                let messages = rv
                    .get("messages")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                crate::ai_tools::analyze_conversation(&gateway, tenant, site, site_name, &messages).await
            }
            "prompt_test" => {
                let rv = a.get("request").cloned().unwrap_or_else(|| json!({}));
                let dry = rv
                    .get("dryRunOnly")
                    .and_then(|v| v.as_bool())
                    .or_else(|| a.get("dryRunOnly").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                match crate::ai_chat::ChatRequest::from_value(&rv) {
                    Err(msg) => json!({"error": msg}),
                    Ok(req) => crate::ai_chat::run_prompt_test(&gateway, &pool, &req, dry).await,
                }
            }
            "scrub_pii" => {
                let text = a.get("text").and_then(|v| v.as_str()).unwrap_or("");
                json!(crate::ai_chat::scrub_pii(text))
            }
            "strip_jargon" => {
                let text = a.get("text").and_then(|v| v.as_str()).unwrap_or("");
                json!(crate::ai_chat::strip_frontstage_jargon(text))
            }
            "detect_lead" => {
                let text = a.get("text").and_then(|v| v.as_str()).unwrap_or("");
                crate::ai_chat::detect_lead_contact(text).unwrap_or(Value::Null)
            }
            "persona_prompt" | "persona_respond" | "persona_stream" => {
                let req_val = a.get("request").cloned().unwrap_or_else(|| json!({}));
                match crate::ai_chat::ChatRequest::from_value(&req_val) {
                    Err(msg) => json!({"error": msg}),
                    Ok(req) => {
                        if action == "persona_prompt" {
                            crate::ai_chat::build_prompt_debug(&gateway, &pool, &req).await
                        } else if action == "persona_respond" {
                            crate::ai_chat::respond_chat(&gateway, &pool, &req).await
                        } else {
                            Value::Array(crate::ai_chat::chat_stream_events(&gateway, &pool, &req).await)
                        }
                    }
                }
            }
            "rag_search" => {
                let query = a.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let audience = a.get("audience").and_then(|v| v.as_str());
                let top_k = a.get("topK").and_then(|v| v.as_i64()).unwrap_or(5);
                let include = a
                    .get("includePublishedFaqs")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let (items, engine) = crate::ai_rag::hybrid_search_chunks(
                    &gateway, &pool, tenant, query, site_id, audience, top_k, include,
                )
                .await;
                json!({"items": items, "engine": engine})
            }
            "find_duplicate" => {
                let question = a.get("questionText").and_then(|v| v.as_str()).unwrap_or("");
                let (cid, score) =
                    crate::ai_rag::find_duplicate_chunk(&gateway, &pool, tenant, question).await;
                json!([cid, score])
            }
            "tokenize" => {
                let text = a.get("text").and_then(|v| v.as_str()).unwrap_or("");
                json!(crate::ai_rag::tokenize(text))
            }
            "normalize" => {
                let v: Vec<f64> = a
                    .get("vector")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_f64()).collect())
                    .unwrap_or_default();
                let (out, orig) = crate::ai_gateway::normalize_embedding_1536(&v);
                json!({"vector": out, "origDim": orig})
            }
            "sql" => {
                let sql = a.get("sql").and_then(|v| v.as_str()).unwrap_or("");
                match sqlx::raw_sql(sql).execute(&pool).await {
                    Ok(_) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "sleep" => {
                let ms = a.get("ms").and_then(|v| v.as_u64()).unwrap_or(0);
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                json!({"ok": true})
            }
            other => json!({"error": format!("unknown action {other}")}),
        };
        results.push(res);
    }
    if is_batch {
        println!("{}", Value::Array(results));
    } else {
        println!("{}", results.into_iter().next().unwrap_or(Value::Null));
    }
    Ok(())
}
