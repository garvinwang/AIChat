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

// ---- Full chat-page config normalization (port of chat-page-config.ts) ----

use crate::faq_portal_config::{get_default_cname_target, sanitize_custom_css, sanitize_hex_color};
use crate::marketing_defaults::MarketingConfig;
use crate::util::{js_or, js_string};
use serde_json::{json, Map};


/// chat-page-config.ts local sanitizeHexColor: only 3/6 hex digits, otherwise ''.
fn sanitize_hex_color_chat(raw: &str) -> String {
    let s = raw.trim();
    let ok = {
        let hex = s.strip_prefix('#').unwrap_or("");
        (hex.len() == 3 || hex.len() == 6) && !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())
    };
    if ok { s.to_string() } else { String::new() }
}

pub fn sanitize_asset_or_http_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.starts_with("/api/v1/public/site-assets/") {
        let re = fancy_regex::Regex::new(
            r"(?i)^/api/v1/public/site-assets/[0-9a-f-]{36}/[0-9a-f-]{36}\.(png|jpe?g|webp|gif|ico)$",
        )
        .expect("regex");
        return if re.is_match(s).unwrap_or(false) {
            s.to_string()
        } else {
            String::new()
        };
    }
    match Url::parse(s) {
        Ok(parsed) => {
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return String::new();
            }
            js_slice(&parsed.to_string(), 600)
        }
        Err(_) => String::new(),
    }
}

pub fn extract_default_hotline_from_marketing(marketing: &MarketingConfig) -> String {
    for act in &marketing.quick_actions {
        if act.enabled {
            if let Some(p) = &act.phone_number {
                let trimmed = p.trim();
                if !trimmed.is_empty() {
                    return js_slice(trimmed, 40);
                }
            }
        }
    }
    String::new()
}

fn bool_field(raw: &Map<String, Value>, key: &str, default: bool) -> bool {
    match raw.get(key) {
        Some(v) => js_truthy(Some(v)),
        None => default,
    }
}

/// Returns the SiteChatPageConfig JSON with the exact key order of the TS object literal.
pub fn normalize_site_chat_page_config(
    raw_json: Option<&Value>,
    site_name: &str,
    chat_mode: &str,
    marketing: &MarketingConfig,
    welcome: &str,
) -> Value {
    let clean_name = {
        let t = site_name.trim();
        if t.is_empty() { "企业客服" } else { t }
    };
    let hotline = extract_default_hotline_from_marketing(marketing);
    let hotline_part = if !hotline.is_empty() {
        format!("详情请拨打 =={hotline}== 获取专属整体解决方案。")
    } else {
        "欢迎在线咨询专属顾问获取 1 对 1 定制方案。".to_string()
    };
    let def_enabled = true;
    let def_sound = true;
    let def_show_powered_by = true;
    let def_show_notice = true;
    let def_show_status = true;
    let def_show_quick_prompts = true;
    let def_show_inline_phone = chat_mode != "service";
    let def_show_sidebar = true;
    let def_show_sidebar_hotline = true;
    let def_show_sidebar_faqs = true;
    let def_launch = "embedded";
    let def_open_target = "new_tab";
    let def_mobile_launch = "same_tab";
    let def_domain_mode = "platform";
    let def_layout = "centered_card";
    let def_allow_platform = true;
    let def_force_primary = false;

    let empty = Map::new();
    let raw = raw_json.and_then(|v| v.as_object()).unwrap_or(&empty);

    let launch_mode = match raw.get("launchMode").and_then(|v| v.as_str()) {
        Some("standalone_redirect") => "standalone_redirect",
        Some("responsive_hybrid") => "responsive_hybrid",
        _ => def_launch,
    };
    let open_target = match raw.get("openTarget").and_then(|v| v.as_str()) {
        Some("popup_window") => "popup_window",
        Some("same_tab") => "same_tab",
        _ => def_open_target,
    };
    let mobile_launch_mode = match raw.get("mobileLaunchMode").and_then(|v| v.as_str()) {
        Some("embedded") => "embedded",
        Some("new_tab") => "new_tab",
        _ => def_mobile_launch,
    };
    let domain_mode = match raw.get("domainMode").and_then(|v| v.as_str()) {
        Some("custom_domain") => "custom_domain",
        Some("custom_url") => "custom_url",
        _ => def_domain_mode,
    };
    let layout_mode = match raw.get("layoutMode").and_then(|v| v.as_str()) {
        Some("fullscreen") => "fullscreen",
        _ => def_layout,
    };

    let mut sidebar_slides: Vec<Value> = Vec::new();
    if let Some(Value::Array(raw_slides)) = raw.get("sidebarSlides") {
        for (idx, item) in raw_slides.iter().enumerate() {
            let Some(rec) = item.as_object() else { continue };
            let image_url = sanitize_asset_or_http_url(&js_or(rec.get("imageUrl"), ""));
            if image_url.is_empty() {
                continue;
            }
            let caption = match rec.get("caption") {
                Some(Value::String(s)) => js_slice(s.trim(), 120),
                _ => String::new(),
            };
            let link_url = sanitize_safe_http_url(&js_or(rec.get("linkUrl"), ""));
            let mut slide = Map::new();
            slide.insert(
                "id".into(),
                json!(js_slice(&js_or(rec.get("id"), &format!("slide_{}", idx + 1)), 40)),
            );
            slide.insert("imageUrl".into(), json!(image_url));
            if !caption.is_empty() {
                slide.insert("caption".into(), json!(caption));
            }
            if !link_url.is_empty() {
                slide.insert("linkUrl".into(), json!(link_url));
            }
            sidebar_slides.push(Value::Object(slide));
            if sidebar_slides.len() >= 5 {
                break;
            }
        }
    }

    let quick_prompts: Vec<Value> = match raw.get("quickPrompts") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|q| {
                let s = if js_truthy(Some(q)) { js_string(Some(q)) } else { String::new() };
                let trimmed = js_slice(s.trim(), 60);
                if trimmed.is_empty() { None } else { Some(json!(trimmed)) }
            })
            .take(6)
            .collect(),
        _ => Vec::new(),
    };

    let str_or_default = |key: &str, default: &str, max_len: usize| -> String {
        match raw.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => js_slice(s.trim(), max_len),
            _ => default.to_string(),
        }
    };
    let str_opt = |key: &str, default: &str, max_len: usize| -> String {
        match raw.get(key) {
            Some(Value::String(s)) => js_slice(s.trim(), max_len),
            _ => default.to_string(),
        }
    };

    let mut obj = Map::new();
    obj.insert("enabled".into(), json!(bool_field(raw, "enabled", def_enabled)));
    obj.insert("launchMode".into(), json!(launch_mode));
    obj.insert("openTarget".into(), json!(open_target));
    obj.insert("mobileLaunchMode".into(), json!(mobile_launch_mode));
    obj.insert(
        "showPopoutButtonInWidget".into(),
        json!(bool_field(raw, "showPopoutButtonInWidget", true)),
    );
    obj.insert("domainMode".into(), json!(domain_mode));
    obj.insert(
        "customUrl".into(),
        json!(sanitize_safe_http_url(&match raw.get("customUrl") {
            Some(Value::String(s)) => s.clone(),
            _ => js_or(raw.get("customUrl"), ""),
        })),
    );
    obj.insert(
        "allowPlatformPathAccess".into(),
        json!(bool_field(raw, "allowPlatformPathAccess", def_allow_platform)),
    );
    obj.insert(
        "forcePrimaryDomain".into(),
        json!(bool_field(raw, "forcePrimaryDomain", def_force_primary)),
    );
    obj.insert("layoutMode".into(), json!(layout_mode));
    obj.insert(
        "pageTitle".into(),
        json!(str_or_default("pageTitle", &format!("{clean_name} - 在线咨询"), 100)),
    );
    obj.insert(
        "headerTitle".into(),
        json!(str_or_default("headerTitle", &format!("{clean_name}正在为您服务"), 100)),
    );
    obj.insert("headerColor".into(), json!(sanitize_hex_color_chat(&js_or(raw.get("headerColor"), ""))));
    obj.insert("logoUrl".into(), json!(sanitize_asset_or_http_url(&js_or(raw.get("logoUrl"), ""))));
    obj.insert("hotlinePhone".into(), json!(str_opt("hotlinePhone", &hotline, 40)));
    obj.insert(
        "soundEnabledDefault".into(),
        json!(bool_field(raw, "soundEnabledDefault", def_sound)),
    );
    obj.insert(
        "showPoweredBy".into(),
        json!(bool_field(raw, "showPoweredBy", def_show_powered_by)),
    );
    obj.insert("poweredByText".into(), json!(str_opt("poweredByText", "", 120)));
    obj.insert(
        "showNoticeBanner".into(),
        json!(bool_field(raw, "showNoticeBanner", def_show_notice)),
    );
    obj.insert(
        "noticeText".into(),
        json!(str_opt(
            "noticeText",
            &format!("您好！欢迎光临{clean_name}，我们为您提供专业产品咨询与 1 对 1 专属服务。{hotline_part}"),
            600
        )),
    );
    obj.insert(
        "showStatusTip".into(),
        json!(bool_field(raw, "showStatusTip", def_show_status)),
    );
    obj.insert(
        "statusTipText".into(),
        json!(str_or_default("statusTipText", "当前由专属 AI 顾问实时在线接待 · 沟通记录严格保密", 200)),
    );
    obj.insert(
        "openingMessage".into(),
        json!(str_opt("openingMessage", welcome, 1000)),
    );
    obj.insert(
        "showQuickPromptsBar".into(),
        json!(bool_field(raw, "showQuickPromptsBar", def_show_quick_prompts)),
    );
    obj.insert("quickPrompts".into(), Value::Array(quick_prompts));
    obj.insert(
        "showInlinePhoneBar".into(),
        json!(bool_field(raw, "showInlinePhoneBar", def_show_inline_phone)),
    );
    obj.insert(
        "inlinePhonePlaceholder".into(),
        json!(str_or_default("inlinePhonePlaceholder", "输入电话号码", 32)),
    );
    obj.insert(
        "inlinePhoneButtonText".into(),
        json!(str_or_default("inlinePhoneButtonText", "电话联系", 16)),
    );
    obj.insert(
        "showSidebar".into(),
        json!(bool_field(raw, "showSidebar", def_show_sidebar)),
    );
    obj.insert("sidebarSlides".into(), Value::Array(sidebar_slides));
    obj.insert(
        "companyIntro".into(),
        json!(str_opt(
            "companyIntro",
            &format!("欢迎来到{clean_name}！我们致力于为客户提供高效、可靠的产品与整体解决方案，详情欢迎随时咨询在线顾问。"),
            600
        )),
    );
    obj.insert(
        "wechatQrUrl".into(),
        json!(sanitize_asset_or_http_url(&js_or(raw.get("wechatQrUrl"), ""))),
    );
    obj.insert(
        "wechatQrCaption".into(),
        json!(str_or_default("wechatQrCaption", "微信扫码添加专属顾问", 60)),
    );
    obj.insert(
        "showSidebarHotline".into(),
        json!(bool_field(raw, "showSidebarHotline", def_show_sidebar_hotline)),
    );
    obj.insert(
        "showSidebarFaqs".into(),
        json!(bool_field(raw, "showSidebarFaqs", def_show_sidebar_faqs)),
    );
    // keep unused imports referenced
    let _ = (sanitize_custom_css, get_default_cname_target);
    Value::Object(obj)
}

/// Mirrors normalizePlatformChatSettings (chat-page-config.ts lines 176-202).
pub fn normalize_platform_chat_settings(model_policy_json: Option<&Value>) -> Value {
    let empty = Map::new();
    let root = model_policy_json.and_then(|v| v.as_object()).unwrap_or(&empty);
    let chat = root.get("chatDomain").and_then(|v| v.as_object()).unwrap_or(&empty);
    let env_public_chat = std::env::var("PUBLIC_CHAT_URL")
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
    let raw_public = match chat.get("publicBaseUrl") {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    };
    let public_base_url = sanitize_safe_http_url(if raw_public.is_empty() { &env_public_chat } else { &raw_public })
        .trim_end_matches('/')
        .to_string();
    let env_cname = std::env::var("CHAT_CNAME_TARGET").unwrap_or_default().trim().to_lowercase();
    let raw_cname = match chat.get("cnameTarget") {
        Some(Value::String(s)) => s.trim().to_lowercase(),
        _ => String::new(),
    };
    let cname_target = if !raw_cname.is_empty() {
        raw_cname
    } else if !env_cname.is_empty() {
        env_cname
    } else {
        get_default_cname_target()
    };
    let default_footer_text = match chat.get("defaultFooterText") {
        Some(Value::String(s)) if !s.trim().is_empty() => js_slice(s.trim(), 120),
        _ => "客服提供智能咨询支持".to_string(),
    };
    json!({
        "publicBaseUrl": public_base_url,
        "cnameTarget": cname_target,
        "defaultFooterText": default_footer_text,
    })
}
