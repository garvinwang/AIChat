//! Port of ChatPageService handoff ticket + sync/handoff token methods
//! (apps/api/src/modules/chat-page.service.ts lines 99-198).

use fancy_regex::Regex;
use rand::RngCore;
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct HandoffTicketPayload {
    pub site_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_email: Option<String>,
    #[serde(default)]
    pub hmac_verified: bool,
}

pub const HANDOFF_TICKET_TTL_SECS: u64 = 60;

/// Mirrors ChatPageService.createHandoffTicket():
/// token = `ct_` + 18 random bytes hex; Redis `od:chat_ticket:{token}` = JSON payload, EX 60.
pub async fn create_handoff_ticket(
    redis: &mut ConnectionManager,
    payload: &HandoffTicketPayload,
) -> Result<String, redis::RedisError> {
    let mut bytes = [0u8; 18];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token = format!("ct_{}", hex::encode(bytes));
    let key = format!("od:chat_ticket:{token}");
    let json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let _: String = redis::cmd("SET")
        .arg(&key)
        .arg(json)
        .arg("EX")
        .arg(HANDOFF_TICKET_TTL_SECS)
        .query_async(redis)
        .await?;
    Ok(token)
}

fn is_valid_ticket_token(token: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)^ct_[a-f0-9]{16,64}$").expect("regex"));
    re.is_match(token).unwrap_or(false)
}

/// Mirrors ChatPageService.consumeHandoffTicket():
/// validate token format -> GET -> DEL -> parse JSON -> check siteKey; any error -> None.
pub async fn consume_handoff_ticket(
    redis: &mut ConnectionManager,
    token: Option<&str>,
    expected_site_key: &str,
) -> Option<HandoffTicketPayload> {
    let token = token?;
    if !is_valid_ticket_token(token) {
        return None;
    }
    let key = format!("od:chat_ticket:{token}");
    // GETDEL is atomic across instances: exactly one concurrent consumer can win.
    let raw: Option<String> = redis::cmd("GETDEL").arg(&key).query_async(redis).await.ok()?;
    let raw = raw?;
    let parsed: HandoffTicketPayload = serde_json::from_str(&raw).ok()?;
    if parsed.site_key != expected_site_key {
        return None;
    }
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redis_url_from_env() -> Option<String> {
        std::env::var("REDIS_URL").ok()
    }

    #[tokio::test]
    async fn ticket_is_one_time_and_site_bound() {
        let Some(url) = redis_url_from_env() else {
            return;
        };
        let Ok(mut redis) = crate::redis_client::create_manager(&url).await else {
            return;
        };
        let payload = HandoffTicketPayload {
            site_key: "sk_live_test_ticket".to_string(),
            visitor_uid: Some("vu_ticket_unit_1".to_string()),
            conversation_id: None,
            from_url: Some("https://example.com/pricing".to_string()),
            from_title: Some("报价".to_string()),
            entry_channel: Some("widget_popout".to_string()),
            prefill: None,
            external_user_id: None,
            visitor_name: None,
            visitor_email: None,
            hmac_verified: false,
        };
        let token = create_handoff_ticket(&mut redis, &payload).await.expect("create ticket");
        assert!(token.starts_with("ct_"));
        assert_eq!(token.len(), 3 + 36);

        // wrong site key -> None, but ticket is consumed
        let wrong = consume_handoff_ticket(&mut redis, Some(&token), "sk_other").await;
        assert!(wrong.is_none());

        // second consumption rejected
        let again = consume_handoff_ticket(&mut redis, Some(&token), "sk_live_test_ticket").await;
        assert!(again.is_none());

        // fresh ticket consumed once successfully, then rejected
        let token2 = create_handoff_ticket(&mut redis, &payload).await.expect("create ticket 2");
        let ok = consume_handoff_ticket(&mut redis, Some(&token2), "sk_live_test_ticket")
            .await
            .expect("first consume");
        assert_eq!(ok, payload);
        let second = consume_handoff_ticket(&mut redis, Some(&token2), "sk_live_test_ticket").await;
        assert!(second.is_none());

        // invalid token formats
        assert!(consume_handoff_ticket(&mut redis, Some("ct_short"), "x").await.is_none());
        assert!(consume_handoff_ticket(&mut redis, Some("nope"), "x").await.is_none());
        assert!(consume_handoff_ticket(&mut redis, None, "x").await.is_none());
    }
}
