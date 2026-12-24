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
    match prepare_chat_session(
        &pool,
        &mut redis,
        &crypto,
        &input,
        &req_info,
        &http,
        &cfg.ai_engine_url,
        &cfg.internal_api_token,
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
