//! Port of the subset of apps/api/src/lib/chat-page-config.ts used by P1.

use crate::util::{js_slice, js_truthy};
use serde_json::Value;
use url::Url;

/// Mirrors normalizeEntryChannel().
pub fn normalize_entry_channel(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("").trim() {
        "widget_redirect" => "widget_redirect",
        "widget_popout" => "widget_popout",
        "standalone_direct" => "standalone_direct",
        "faq_portal" => "faq_portal",
        _ => "widget_embedded",
    }
}

pub fn is_valid_entry_channel(raw: &str) -> bool {
    matches!(
        raw,
        "widget_embedded" | "widget_redirect" | "widget_popout" | "standalone_direct" | "faq_portal"
    )
}

/// Mirrors sanitizeSafeHttpUrl().
pub fn sanitize_safe_http_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    match Url::parse(s) {
        Ok(parsed) => {
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return String::new();
            }
            js_slice(&parsed.to_string(), 800)
        }
        Err(_) => String::new(),
    }
}

/// Mirrors normalizePlatformChatSettings().publicBaseUrl.
pub fn platform_public_base_url(model_policy_json: Option<&Value>) -> String {
    let chat = model_policy_json
        .and_then(|v| v.get("chatDomain"))
        .and_then(|v| v.as_object());
    let env_public = std::env::var("PUBLIC_CHAT_URL")
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
    let raw_public = chat
        .and_then(|c| c.get("publicBaseUrl"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let candidate = if raw_public.is_empty() { env_public } else { raw_public };
    sanitize_safe_http_url(&candidate)
        .trim_end_matches('/')
        .to_string()
}

/// JS `new URL(url).host.toLowerCase()`.
pub fn url_host_lower(url_str: &str) -> Option<String> {
    let parsed = Url::parse(url_str).ok()?;
    let hostname = parsed.host_str()?.to_lowercase();
    let host = match parsed.port() {
        Some(p) => format!("{hostname}:{p}"),
        None => hostname,
    };
    Some(host)
}

// Keep the import used even if platform helper is the only consumer today.
#[allow(dead_code)]
fn _truthy_keepalive(v: Option<&Value>) -> bool {
    js_truthy(v)
}
