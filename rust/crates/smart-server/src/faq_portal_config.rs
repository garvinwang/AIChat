//! Port of apps/api/src/lib/faq-portal-config.ts + sanitizers from packages/faq-engine.

use crate::util::{js_number, js_or, js_slice, js_string, js_truthy};
use chrono::{Datelike, Utc};
use fancy_regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;
use url::Url;

#[derive(Clone, Debug)]
pub struct FullFaqSettings {
    pub module_enabled: bool,
    pub hide_menu_when_disabled: bool,
    pub public_portal_enabled: bool,
    pub global_hub_enabled: bool,
    pub disabled_portal_action: String,
    pub disabled_redirect_url: String,
    pub disabled_redirect_status: u16,
    pub cname_target: String,
    pub default_theme_key: String,
    pub auto_trigger_on_resolve: bool,
    pub auto_publish_enabled: bool,
    pub auto_publish_confidence: f64,
    pub require_review_for_updates: bool,
    pub duplicate_similarity_threshold: f64,
    pub sync_to_knowledge_base: bool,
}

#[derive(Clone, Debug)]
pub struct HeaderLink {
    pub label: String,
    pub url: String,
    pub external: bool,
}

#[derive(Clone, Debug)]
pub struct SiteFaqConfig {
    pub faq_enabled: bool,
    pub portal_enabled: bool,
    pub disabled_action: String,
    pub redirect_url: String,
    pub redirect_status: u16,
    pub preserve_path_on_redirect: bool,
    pub allow_default_path_access: bool,
    pub force_primary_domain: bool,
    pub include_global_faqs: bool,
    pub page_size: i64,
    pub portal_title: String,
    pub portal_subtitle: String,
    pub logo_url: String,
    pub favicon_url: String,
    pub home_url: String,
    pub footer_text: String,
    pub header_links: Vec<HeaderLink>,
    pub seo_description: String,
    pub seo_robots_index: bool,
    pub embed_widget: bool,
    pub theme_key: String,
    pub custom_css: String,
}

#[derive(Clone, Debug)]
pub struct SiteFaqDomainInfo {
    pub id: String,
    pub site_id: String,
    pub domain: String,
    pub is_primary: bool,
    pub protocol: String,
    pub verification_status: String,
    pub dns_record_type: String,
    pub resolved_targets: Vec<String>,
    pub last_checked_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

pub fn is_valid_theme_key(key: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,47}$").expect("regex"));
    re.is_match(key).unwrap_or(false)
}

fn replace_ci(input: &str, re: &Regex, replacement: &str) -> String {
    let mut out = String::new();
    let mut last = 0usize;
    for m in re.find_iter(input).flatten() {
        out.push_str(&input[last..m.start()]);
        out.push_str(replacement);
        last = m.end();
    }
    out.push_str(&input[last..]);
    out
}

pub fn sanitize_custom_css(raw: &str) -> String {
    let input = raw.trim();
    if input.is_empty() {
        return String::new();
    }
    let sliced = js_slice(input, 20_000);
    static R1: OnceLock<Regex> = OnceLock::new();
    static R2: OnceLock<Regex> = OnceLock::new();
    static R3: OnceLock<Regex> = OnceLock::new();
    static R4: OnceLock<Regex> = OnceLock::new();
    static R5: OnceLock<Regex> = OnceLock::new();
    let r1 = R1.get_or_init(|| Regex::new(r"(?i)</\s*style").expect("regex"));
    let r2 = R2.get_or_init(|| Regex::new(r"(?i)<\s*script").expect("regex"));
    let r3 = R3.get_or_init(|| Regex::new(r"(?i)@import\b").expect("regex"));
    let r4 = R4.get_or_init(|| Regex::new(r"(?i)expression\s*\(").expect("regex"));
    let r5 = R5.get_or_init(|| Regex::new(r"(?i)javascript\s*:").expect("regex"));
    let out = replace_ci(&sliced, r1, "/* blocked */");
    let out = replace_ci(&out, r2, "/* blocked */");
    let out = replace_ci(&out, r3, "/* blocked-import */");
    let out = replace_ci(&out, r4, "/* blocked-expr */(");
    replace_ci(&out, r5, "/* blocked-js */:")
}

pub fn sanitize_hex_color(raw: &str, fallback: &str) -> String {
    let val = raw.trim();
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^#[0-9a-fA-F]{3,8}$").expect("regex"));
    if re.is_match(val).unwrap_or(false) {
        val.to_string()
    } else {
        fallback.to_string()
    }
}

pub fn sanitize_http_url(raw: &str) -> String {
    let val = raw.trim();
    if val.is_empty() {
        return String::new();
    }
    if val.starts_with('/') && !val.starts_with("//") {
        return val.to_string();
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)^https?://").expect("regex"));
    if re.is_match(val).unwrap_or(false) {
        val.to_string()
    } else {
        String::new()
    }
}

pub fn strip_port_from_host(raw_host: &str) -> String {
    let raw = raw_host.trim().to_lowercase();
    if raw.is_empty() {
        return String::new();
    }
    if raw.starts_with('[') {
        return match raw.find(']') {
            Some(end) if end > 0 => raw[1..end].to_string(),
            _ => raw,
        };
    }
    let before_port = raw.split(':').next().unwrap_or("");
    before_port.trim_end_matches('.').to_string()
}

pub fn get_default_cname_target() -> String {
    if let Ok(v) = std::env::var("FAQ_CNAME_TARGET") {
        let t = v.trim().to_lowercase();
        if !t.is_empty() {
            return t;
        }
    }
    if let Ok(pub_url) = std::env::var("PUBLIC_WEB_URL") {
        let p = pub_url.trim().to_string();
        if !p.is_empty() {
            if let Ok(url) = Url::parse(&p) {
                if let Some(host) = url.host_str() {
                    let host = host.to_lowercase();
                    let ipv4 = Regex::new(r"^\d{1,3}(?:\.\d{1,3}){3}$").expect("regex");
                    if !host.is_empty()
                        && host != "localhost"
                        && host != "127.0.0.1"
                        && !ipv4.is_match(&host).unwrap_or(false)
                    {
                        return host;
                    }
                }
            }
        }
    }
    "faq-edge.yourcompany.com".to_string()
}

pub fn normalize_disabled_action(raw: Option<&Value>) -> String {
    match raw.and_then(|v| v.as_str()) {
        Some("redirect") => "redirect".to_string(),
        Some("maintenance") => "maintenance".to_string(),
        _ => "not_found".to_string(),
    }
}

fn bool_field(obj: &Map<String, Value>, key: &str, default: bool) -> bool {
    match obj.get(key) {
        Some(v) => js_truthy(Some(v)),
        None => default,
    }
}

fn str_trim_field(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    }
}

pub fn normalize_platform_faq_settings(model_policy_json: Option<&Value>) -> FullFaqSettings {
    let empty = Map::new();
    let root = model_policy_json
        .and_then(|v| v.as_object())
        .unwrap_or(&empty);
    let mod_obj = root
        .get("faqModule")
        .and_then(|v| v.as_object())
        .unwrap_or(&empty);
    let auto = root
        .get("faqAutomation")
        .and_then(|v| v.as_object())
        .unwrap_or(&empty);

    let raw_theme = js_or(mod_obj.get("defaultThemeKey"), "default")
        .trim()
        .to_lowercase();
    let status = match mod_obj.get("disabledRedirectStatus") {
        Some(v) if js_number(Some(v)) == 301.0 => 301u16,
        _ => 302u16,
    };
    let cname = {
        let t = str_trim_field(mod_obj, "cnameTarget");
        if t.is_empty() {
            get_default_cname_target()
        } else {
            t.to_lowercase()
        }
    };
    let conf_or_default = |key: &str, default: f64| -> f64 {
        match auto.get(key) {
            None | Some(Value::Null) => default,
            Some(v) => js_number(Some(v)),
        }
    };

    FullFaqSettings {
        module_enabled: bool_field(mod_obj, "moduleEnabled", true),
        hide_menu_when_disabled: bool_field(mod_obj, "hideMenuWhenDisabled", false),
        public_portal_enabled: bool_field(mod_obj, "publicPortalEnabled", true),
        global_hub_enabled: bool_field(mod_obj, "globalHubEnabled", true),
        disabled_portal_action: normalize_disabled_action(mod_obj.get("disabledPortalAction")),
        disabled_redirect_url: str_trim_field(mod_obj, "disabledRedirectUrl"),
        disabled_redirect_status: status,
        cname_target: cname,
        default_theme_key: if is_valid_theme_key(&raw_theme) {
            raw_theme
        } else {
            "default".to_string()
        },
        auto_trigger_on_resolve: bool_field(auto, "autoTriggerOnResolve", true),
        auto_publish_enabled: bool_field(auto, "autoPublishEnabled", true),
        auto_publish_confidence: conf_or_default("autoPublishConfidence", 0.85),
        require_review_for_updates: bool_field(auto, "requireReviewForUpdates", false),
        duplicate_similarity_threshold: conf_or_default("duplicateSimilarityThreshold", 0.56),
        sync_to_knowledge_base: bool_field(auto, "syncToKnowledgeBase", true),
    }
}

pub fn normalize_site_faq_config(
    raw_json: Option<&Value>,
    site_name: &str,
    primary_site_domain: &str,
    default_theme_key: &str,
) -> SiteFaqConfig {
    let empty = Map::new();
    let raw = raw_json.as_ref().and_then(|v| v.as_object()).unwrap_or(&empty);
    let raw_theme = js_or(raw.get("themeKey"), default_theme_key)
        .trim()
        .to_lowercase();
    let page_size_num = match raw.get("pageSize") {
        None | Some(Value::Null) => 12.0,
        Some(v) => js_number(Some(v)),
    };
    let clamped_page_size = if page_size_num.is_finite() {
        page_size_num.round().clamp(6.0, 50.0) as i64
    } else {
        12
    };

    let mut header_links: Vec<HeaderLink> = Vec::new();
    if let Some(Value::Array(raw_links)) = raw.get("headerLinks") {
        for item in raw_links {
            let Some(rec) = item.as_object() else { continue };
            let label = js_slice(&js_or(rec.get("label"), "").trim().to_string(), 40);
            let url = sanitize_http_url(&js_or(rec.get("url"), ""));
            if label.is_empty() || url.is_empty() {
                continue;
            }
            let external = match rec.get("external") {
                Some(_) => js_truthy(rec.get("external")),
                None => {
                    let re = Regex::new(r"(?i)^https?://").expect("regex");
                    re.is_match(&url).unwrap_or(false)
                }
            };
            header_links.push(HeaderLink {
                label,
                url,
                external,
            });
            if header_links.len() >= 6 {
                break;
            }
        }
    }

    let fallback_home_url = if !primary_site_domain.is_empty()
        && !primary_site_domain.starts_with("127.0.0.1")
        && !primary_site_domain.starts_with("localhost")
    {
        if primary_site_domain.starts_with("http") {
            primary_site_domain.to_string()
        } else {
            format!("https://{primary_site_domain}")
        }
    } else {
        String::new()
    };

    let year = Utc::now().year();
    let status = match raw.get("redirectStatus") {
        Some(v) if js_number(Some(v)) == 301.0 => 301u16,
        _ => 302u16,
    };

    let str_field_trim = |key: &str| -> String {
        match raw.get(key) {
            Some(Value::String(s)) => s.trim().to_string(),
            _ => String::new(),
        }
    };

    let portal_title = {
        let t = str_field_trim("portalTitle");
        if t.is_empty() {
            format!("{site_name} · 帮助中心")
        } else {
            js_slice(&t, 100)
        }
    };
    let portal_subtitle = {
        let t = str_field_trim("portalSubtitle");
        if t.is_empty() {
            "所有 FAQ 文档均基于企业权威知识库、核心业务关键词与真实用户咨询自动沉淀并持续完善。".to_string()
        } else {
            js_slice(&t, 260)
        }
    };
    let footer_text = {
        let t = str_field_trim("footerText");
        if t.is_empty() {
            format!("© {year} {site_name} · 由 客服系统（AIChat）自进化 FAQ 引擎驱动")
        } else {
            js_slice(&t, 240)
        }
    };
    let seo_description = {
        let t = str_field_trim("seoDescription");
        if t.is_empty() {
            format!("{site_name}官方常见问题、操作指南与权威解答")
        } else {
            js_slice(&t, 260)
        }
    };
    let home_url = match raw.get("homeUrl") {
        Some(Value::String(s)) => sanitize_http_url(s),
        _ => fallback_home_url,
    };
    let logo_url = match raw.get("logoUrl") {
        Some(Value::String(s)) => sanitize_http_url(s),
        _ => String::new(),
    };
    let favicon_url = match raw.get("faviconUrl") {
        Some(Value::String(s)) => sanitize_http_url(s),
        _ => String::new(),
    };

    SiteFaqConfig {
        faq_enabled: bool_field(raw, "faqEnabled", true),
        portal_enabled: bool_field(raw, "portalEnabled", true),
        disabled_action: normalize_disabled_action(raw.get("disabledAction")),
        redirect_url: str_field_trim("redirectUrl"),
        redirect_status: status,
        preserve_path_on_redirect: bool_field(raw, "preservePathOnRedirect", false),
        allow_default_path_access: bool_field(raw, "allowDefaultPathAccess", true),
        force_primary_domain: bool_field(raw, "forcePrimaryDomain", false),
        include_global_faqs: bool_field(raw, "includeGlobalFaqs", true),
        page_size: clamped_page_size,
        portal_title,
        portal_subtitle,
        logo_url,
        favicon_url,
        home_url,
        footer_text,
        header_links,
        seo_description,
        seo_robots_index: bool_field(raw, "seoRobotsIndex", true),
        embed_widget: bool_field(raw, "embedWidget", true),
        theme_key: if is_valid_theme_key(&raw_theme) {
            raw_theme
        } else {
            "default".to_string()
        },
        custom_css: sanitize_custom_css(match raw.get("customCss") {
            Some(Value::String(s)) => s,
            _ => "",
        }),
    }
}

pub fn is_redirect_self_loop(
    redirect_url: &str,
    current_host: &str,
    current_path: &str,
    preserve_path: bool,
) -> bool {
    if redirect_url.is_empty() {
        return true;
    }
    let Ok(target) = Url::parse(redirect_url) else {
        return true;
    };
    let req_host = strip_port_from_host(current_host);
    let target_host = target.host_str().unwrap_or("").to_lowercase();
    if target_host != req_host {
        return false;
    }
    if preserve_path {
        return true;
    }
    let target_path_raw = target.path().trim_end_matches('/');
    let target_path = if target_path_raw.is_empty() { "/" } else { target_path_raw };
    let cur_path_raw = current_path.trim_end_matches('/');
    let cur_path = if cur_path_raw.is_empty() { "/" } else { cur_path_raw };
    target_path == cur_path
}

pub fn build_redirect_target_url(
    base_redirect_url: &str,
    request_path: &str,
    request_query_string: &str,
    preserve_path: bool,
) -> String {
    let Ok(mut parsed) = Url::parse(base_redirect_url) else {
        return base_redirect_url.to_string();
    };
    if preserve_path {
        let base_path = parsed.path().trim_end_matches('/').to_string();
        let suffix = if request_path.starts_with('/') {
            request_path.to_string()
        } else {
            format!("/{request_path}")
        };
        let mut new_path = format!("{base_path}{}", if suffix == "/" { "" } else { &suffix });
        if new_path.is_empty() {
            new_path = "/".to_string();
        }
        parsed.set_path(&new_path);
        if !request_query_string.is_empty() {
            let existing: Vec<(String, String)> =
                url::form_urlencoded::parse(parsed.query().unwrap_or("").as_bytes())
                    .into_owned()
                    .collect();
            let existing_keys: std::collections::HashSet<String> =
                existing.iter().map(|(k, _)| k.clone()).collect();
            let extra: Vec<(String, String)> =
                url::form_urlencoded::parse(request_query_string.as_bytes())
                    .into_owned()
                    .collect();
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in &existing {
                ser.append_pair(k, v);
            }
            for (k, v) in &extra {
                if !existing_keys.contains(k.as_str()) {
                    ser.append_pair(k, v);
                }
            }
            parsed.set_query(Some(&ser.finish()));
        }
    }
    parsed.to_string()
}

// keep unused imports referenced
#[allow(dead_code)]
fn _keepalive(v: Option<&Value>) -> String {
    js_string(v)
}
