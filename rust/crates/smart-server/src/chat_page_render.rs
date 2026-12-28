//! Port of ChatPageController + the standalone-page parts of ChatPageService
//! (apps/api/src/modules/chat-page.controller.ts / chat-page.service.ts).

use crate::chat_page::consume_handoff_ticket;
use crate::chat_page_config::{
    normalize_entry_channel, normalize_platform_chat_settings, normalize_site_chat_page_config,
    sanitize_safe_http_url,
};
use crate::crypto::Crypto;
use crate::faq_markdown::escape_html;
use crate::faq_portal_config::{normalize_site_faq_config, strip_port_from_host};
use crate::marketing_defaults::{normalize_chat_mode, normalize_marketing_config, MarketingConfig};
use crate::state::AppState;
use crate::tenant::platform_tenant_id;
use crate::util::{js_encode_uri_component, js_or, js_slice, js_string, js_truthy};
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

fn header_first(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn iso_ms(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn row_date(r: &sqlx::postgres::PgRow, col: &str) -> Option<String> {
    r.try_get::<Option<DateTime<Utc>>, _>(col)
        .ok()
        .flatten()
        .map(iso_ms)
}

fn format_chat_domain_row(r: &sqlx::postgres::PgRow) -> Value {
    let protocol = if r.try_get::<Option<String>, _>("protocol").ok().flatten().as_deref() == Some("http") {
        "http"
    } else {
        "https"
    };
    let verification_status = match r.try_get::<Option<String>, _>("verification_status").ok().flatten().as_deref() {
        Some("verified") => "verified",
        Some("failed") => "failed",
        _ => "pending",
    };
    let dns_record_type = if r.try_get::<Option<String>, _>("dns_record_type").ok().flatten().as_deref() == Some("A") {
        "A"
    } else {
        "CNAME"
    };
    let now_iso = iso_ms(Utc::now());
    json!({
        "id": r.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
        "siteId": r.try_get::<Uuid, _>("site_id").map(|u| u.to_string()).unwrap_or_default(),
        "domain": r.try_get::<String, _>("domain").unwrap_or_default(),
        "isPrimary": r.try_get::<bool, _>("is_primary").unwrap_or(false),
        "protocol": protocol,
        "verificationStatus": verification_status,
        "dnsRecordType": dns_record_type,
        "resolvedTargets": r.try_get::<Vec<String>, _>("resolved_targets").unwrap_or_default(),
        "lastCheckedAt": row_date(r, "last_checked_at"),
        "lastError": r.try_get::<Option<String>, _>("last_error").ok().flatten(),
        "createdAt": row_date(r, "created_at").unwrap_or_else(|| now_iso.clone()),
        "updatedAt": row_date(r, "updated_at").unwrap_or(now_iso),
    })
}

pub struct ChatHostMatch {
    pub site_key: String,
    pub site_id: String,
    pub matched_domain: Value,
}

/// Mirrors ChatPageService.resolveSiteByChatHost().
pub async fn resolve_site_by_chat_host(
    state: &AppState,
    raw_host: &str,
) -> Option<ChatHostMatch> {
    let clean_host = strip_port_from_host(raw_host);
    if clean_host.is_empty() {
        return None;
    }
    let cache_key = format!("chat:domain:{clean_host}");
    if let Some(mut redis) = state.redis.clone() {
        if let Ok(Some(cached)) = redis::cmd("GET")
            .arg(&cache_key)
            .query_async::<Option<String>>(&mut redis)
            .await
        {
            if cached == "__NONE__" {
                return None;
            }
            if !cached.is_empty() {
                if let Ok(parsed) = serde_json::from_str::<Value>(&cached) {
                    let site_key = parsed.get("siteKey").and_then(|v| v.as_str()).unwrap_or("");
                    let site_id = parsed.get("siteId").and_then(|v| v.as_str()).unwrap_or("");
                    if !site_key.is_empty() && !site_id.is_empty() {
                        if let Some(md) = parsed.get("matchedDomain") {
                            return Some(ChatHostMatch {
                                site_key: site_key.to_string(),
                                site_id: site_id.to_string(),
                                matched_domain: md.clone(),
                            });
                        }
                    }
                }
            }
        }
    }
    let row = sqlx::query(
        "SELECT d.*, s.site_key
         FROM site_chat_domains d
         JOIN sites s ON s.id = d.site_id
         WHERE d.domain = $1
         LIMIT 1",
    )
    .bind(&clean_host)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();
    let Some(row) = row else {
        if let Some(mut redis) = state.redis.clone() {
            let _: Result<String, _> = redis::cmd("SET")
                .arg(&cache_key)
                .arg("__NONE__")
                .arg("EX")
                .arg(10)
                .query_async(&mut redis)
                .await;
        }
        return None;
    };
    let result = ChatHostMatch {
        site_key: row.try_get::<String, _>("site_key").unwrap_or_default(),
        site_id: row
            .try_get::<Uuid, _>("site_id")
            .map(|u| u.to_string())
            .unwrap_or_default(),
        matched_domain: format_chat_domain_row(&row),
    };
    if let Some(mut redis) = state.redis.clone() {
        let cache_val = json!({
            "siteKey": result.site_key,
            "siteId": result.site_id,
            "matchedDomain": result.matched_domain,
        });
        let _: Result<String, _> = redis::cmd("SET")
            .arg(&cache_key)
            .arg(cache_val.to_string())
            .arg("EX")
            .arg(30)
            .query_async(&mut redis)
            .await;
    }
    Some(result)
}

pub struct ChatPageSite {
    pub id: String,
    pub tenant_id: String,
    pub site_key: String,
    pub name: String,
    pub status: String,
    pub theme_color: String,
    pub brand_title: String,
    pub welcome: String,
    pub quick_prompts: Vec<String>,
    pub chat_mode: String,
    pub marketing_config: MarketingConfig,
    pub chat_page_config: Value,
    pub chat_domains: Vec<Value>,
    pub primary_chat_domain: Option<Value>,
    pub faq_portal_base_url: String,
    pub sidebar_faqs: Vec<Value>,
}

pub struct LoadedChatPage {
    pub site: ChatPageSite,
    pub platform: Value,
}

fn repo_releases_root(state: &AppState) -> std::path::PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let root = if cwd.join("docker-compose.yml").exists() {
        cwd
    } else if let Some(parent) = cwd.parent() {
        if parent.join("docker-compose.yml").exists() {
            parent.to_path_buf()
        } else {
            cwd
        }
    } else {
        cwd
    };
    let p = std::path::PathBuf::from(&state.cfg.releases_dir);
    if p.is_absolute() { p } else { root.join(p) }
}

fn get_widget_release_version(state: &AppState) -> String {
    let meta_path = repo_releases_root(state)
        .join("widget")
        .join("current")
        .join("release-meta.json");
    if let Ok(s) = std::fs::read_to_string(&meta_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&s) {
            if let Some(rn) = v.get("releaseNo").and_then(|x| x.as_str()) {
                if !rn.is_empty() {
                    return rn.to_string();
                }
            }
        }
    }
    "2.2.0".to_string()
}

pub async fn load_site_for_chat_page(
    state: &AppState,
    site_key: &str,
    request_origin: &str,
) -> Option<LoadedChatPage> {
    let row = sqlx::query("SELECT * FROM sites WHERE site_key = $1 LIMIT 1")
        .bind(site_key)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()?;

    let tenant_policy: Option<Value> =
        sqlx::query_scalar("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
            .bind(platform_tenant_id())
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
    let platform = normalize_platform_chat_settings(tenant_policy.as_ref());

    let site_id: Uuid = row.try_get("id").ok()?;
    let site_tenant_id: Uuid = row.try_get("tenant_id").ok()?;
    let site_id_s = site_id.to_string();
    let chat_domain_rows = sqlx::query(
        "SELECT * FROM site_chat_domains WHERE tenant_id = $1::uuid AND site_id = $2 ORDER BY is_primary DESC, created_at ASC",
    )
    .bind(site_tenant_id)
    .bind(site_id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    let faq_domain_row = sqlx::query(
        "SELECT domain, protocol, is_primary FROM site_faq_domains WHERE tenant_id = $1::uuid AND site_id = $2 ORDER BY is_primary DESC, created_at ASC LIMIT 1",
    )
    .bind(site_tenant_id)
    .bind(site_id)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();

    let theme: Value = row
        .try_get::<Option<Value>, _>("theme_json")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let theme_obj = theme.as_object();
    let name: String = row.try_get("name").unwrap_or_default();
    let allowed_domains: Vec<String> = row.try_get("allowed_domains").unwrap_or_default();
    let chat_mode_raw: Option<String> = row.try_get("chat_mode").ok();
    let chat_mode = normalize_chat_mode(
        chat_mode_raw
            .as_deref()
            .map(|s| Value::String(s.to_string()))
            .as_ref(),
    )
    .to_string();
    let marketing_json: Option<Value> = row.try_get("marketing_config_json").ok();
    let marketing_config = normalize_marketing_config(marketing_json.as_ref(), &name, &chat_mode);
    let welcome = theme_obj
        .map(|o| {
            js_or(
                o.get("welcome"),
                &format!(
                    "您好！我是{}（{}），请问有什么可以帮您？",
                    marketing_config.persona_name, marketing_config.persona_title
                ),
            )
        })
        .unwrap_or_else(|| {
            format!(
                "您好！我是{}（{}），请问有什么可以帮您？",
                marketing_config.persona_name, marketing_config.persona_title
            )
        });
    let cfg_json: Option<Value> = row.try_get("chat_page_config_json").ok();
    let chat_page_config =
        normalize_site_chat_page_config(cfg_json.as_ref(), &name, &chat_mode, &marketing_config, &welcome);
    let faq_config_json: Option<Value> = row.try_get("faq_config_json").ok();
    let faq_config = normalize_site_faq_config(
        faq_config_json.as_ref(),
        &name,
        allowed_domains.first().map(|s| s.as_str()).unwrap_or(""),
        "default",
    );

    let chat_domains: Vec<Value> = chat_domain_rows.iter().map(format_chat_domain_row).collect();
    let primary_chat_domain = chat_domains
        .iter()
        .find(|d| d.get("isPrimary").and_then(|v| v.as_bool()).unwrap_or(false))
        .cloned()
        .or_else(|| chat_domains.first().cloned());

    let faq_portal_base_url = match &faq_domain_row {
        Some(fr) => {
            let protocol = if fr.try_get::<Option<String>, _>("protocol").ok().flatten().as_deref() == Some("http") {
                "http"
            } else {
                "https"
            };
            let domain: String = fr.try_get("domain").unwrap_or_default();
            format!("{protocol}://{domain}")
        }
        None => format!(
            "{}/faq/site/{}",
            request_origin.trim_end_matches('/'),
            js_encode_uri_component(site_key)
        ),
    };

    let mut sidebar_faqs: Vec<Value> = Vec::new();
    let show_sidebar = chat_page_config.get("showSidebar").and_then(|v| v.as_bool()).unwrap_or(false);
    let show_sidebar_faqs = chat_page_config.get("showSidebarFaqs").and_then(|v| v.as_bool()).unwrap_or(false);
    if show_sidebar && show_sidebar_faqs && faq_config.faq_enabled {
        let scope_clause = if faq_config.include_global_faqs {
            "(site_id = $2 OR site_id IS NULL)"
        } else {
            "site_id = $2"
        };
        let sql = format!(
            "SELECT id, slug, question, category FROM faq_documents WHERE tenant_id = $1::uuid AND status = 'published' AND audience = 'public' AND {scope_clause} ORDER BY question_hit_count DESC, page_views DESC, updated_at DESC LIMIT 5"
        );
        let faq_rows = sqlx::query(&sql)
            .bind(site_tenant_id)
            .bind(site_id)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default();
        for f in &faq_rows {
            let id: Uuid = f.try_get("id").unwrap_or_default();
            let slug: String = f.try_get("slug").unwrap_or_default();
            let category: String = f.try_get("category").unwrap_or_default();
            let category = if category.is_empty() { "常见问题".to_string() } else { category };
            sidebar_faqs.push(json!({
                "id": id.to_string(),
                "slug": slug,
                "question": f.try_get::<String, _>("question").unwrap_or_default(),
                "category": category,
                "url": format!("{faq_portal_base_url}/p/{}", js_encode_uri_component(&slug)),
            }));
        }
    }

    let site_quick_prompts: Vec<String> = theme_obj
        .and_then(|o| o.get("quickPrompts"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|q| {
                    let s = if js_truthy(Some(q)) { js_string(Some(q)) } else { String::new() };
                    s.trim().to_string()
                })
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let cfg_quick_prompts: Vec<String> = chat_page_config
        .get("quickPrompts")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let quick_prompts = if !cfg_quick_prompts.is_empty() {
        cfg_quick_prompts
    } else {
        site_quick_prompts
    };

    let theme_color = theme_obj
        .map(|o| js_or(o.get("themeColor"), "#0F62FE"))
        .unwrap_or_else(|| "#0F62FE".to_string());
    let brand_title = theme_obj
        .map(|o| js_or(o.get("brandTitle"), &format!("{name} AI 顾问")))
        .unwrap_or_else(|| format!("{name} AI 顾问"));

    Some(LoadedChatPage {
        site: ChatPageSite {
            tenant_id: site_tenant_id.to_string(),
            id: site_id_s,
            site_key: row.try_get::<String, _>("site_key").unwrap_or_default(),
            name,
            status: row
                .try_get::<Option<String>, _>("status")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "active".to_string()),
            theme_color,
            brand_title,
            welcome,
            quick_prompts,
            chat_mode,
            marketing_config,
            chat_page_config,
            chat_domains,
            primary_chat_domain,
            faq_portal_base_url,
            sidebar_faqs,
        },
        platform,
    })
}

/// Mirrors ChatPageService.loadHandoffConversation().
pub async fn load_handoff_conversation(
    pool: &PgPool,
    crypto: &Crypto,
    tenant_id: &str,
    site_id: &str,
    site_key: &str,
    conversation_id: &str,
    visitor_uid: Option<&str>,
) -> Option<Value> {
    let conv = sqlx::query(
        "SELECT c.id, c.status, c.lead_captured, c.assignee_agent_id, v.visitor_uid
         FROM conversations c
         JOIN visitors v ON v.id = c.visitor_id
         WHERE c.id = $1::uuid AND c.site_id = $2::uuid AND c.tenant_id = $3::uuid
         LIMIT 1",
    )
    .bind(conversation_id)
    .bind(site_id)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;

    let conv_id: Uuid = conv.try_get("id").ok()?;
    let conv_visitor_uid: Option<String> = conv.try_get("visitor_uid").ok().flatten();
    if let (Some(vu), Some(cvu)) = (visitor_uid, conv_visitor_uid.as_deref()) {
        if !vu.is_empty() && cvu != vu {
            return None;
        }
    }
    let msg_rows = sqlx::query(
        "SELECT id, sender_type, content, citations_json, created_at
         FROM messages
         WHERE conversation_id = $1::uuid AND internal_note = FALSE
         ORDER BY created_at ASC
         LIMIT 60",
    )
    .bind(conv_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let eff_uid = conv_visitor_uid
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| visitor_uid.filter(|s| !s.is_empty()).map(|s| s.to_string()))
        .unwrap_or_default();
    let sync_token = if eff_uid.is_empty() {
        String::new()
    } else {
        crypto.sign_sync_token(site_key, &conv_id.to_string(), &eff_uid)
    };
    let status: String = conv
        .try_get::<Option<String>, _>("status")
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ai_active".to_string());
    let assignee: Option<String> = conv.try_get("assignee_agent_id").ok().flatten();
    let mut messages: Vec<Value> = Vec::new();
    for m in &msg_rows {
        let mid: Uuid = m.try_get("id").unwrap_or_default();
        let sender_type: String = m.try_get("sender_type").unwrap_or_default();
        let sender = if ["visitor", "ai", "agent", "system"].contains(&sender_type.as_str()) {
            sender_type
        } else {
            "ai".to_string()
        };
        let citations = match m.try_get::<Option<Value>, _>("citations_json").ok().flatten() {
            Some(Value::Array(a)) => Value::Array(a),
            _ => json!([]),
        };
        let created = row_date(m, "created_at").unwrap_or_else(|| iso_ms(Utc::now()));
        messages.push(json!({
            "id": mid.to_string(),
            "sender": sender,
            "content": m.try_get::<String, _>("content").unwrap_or_default(),
            "createdAt": created,
            "citations": citations,
        }));
    }
    Some(json!({
        "conversationId": conv_id.to_string(),
        "status": status,
        "leadCaptured": conv.try_get::<bool, _>("lead_captured").unwrap_or(false),
        "assigneeAgentName": assignee,
        "syncToken": sync_token,
        "messages": messages,
    }))
}

/// Mirrors safeJsonForScriptTag().
fn safe_json_for_script_tag(v: &Value) -> String {
    serde_json::to_string(v)
        .unwrap_or_else(|_| "null".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub struct RenderChatPageParams<'a> {
    pub site: &'a ChatPageSite,
    pub platform: &'a Value,
    pub api_base: &'a str,
    pub from_url: &'a str,
    pub from_title: &'a str,
    pub initial_visitor_uid: &'a str,
    pub entry_channel: &'a str,
    pub prefill: &'a str,
    pub handoff_conversation: Value,
    pub handoff_user: Value,
    pub had_ticket: bool,
    pub release_ver: &'a str,
    pub ai_enabled: bool,
    pub service_status: &'a str,
    pub notice_text: &'a str,
    pub lead_capture_enabled: bool,
}

/// Mirrors ChatPageService.renderChatPageHtml().
pub fn render_chat_page_html(p: &RenderChatPageParams) -> String {
    let cfg = &p.site.chat_page_config;
    let brand_color = cfg
        .get("headerColor")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if p.site.theme_color.is_empty() {
                "#0F62FE".to_string()
            } else {
                p.site.theme_color.clone()
            }
        });
    let powered_by_text = match cfg.get("poweredByText").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => p
            .platform
            .get("defaultFooterText")
            .and_then(|v| v.as_str())
            .unwrap_or("客服提供智能咨询支持")
            .to_string(),
    };
    let mut chat_page_cfg = cfg.clone();
    if let Some(obj) = chat_page_cfg.as_object_mut() {
        obj.insert("poweredByText".into(), json!(powered_by_text));
    }

    let boot = json!({
        "apiBase": p.api_base,
        "aiEnabled": p.ai_enabled,
        "serviceStatus": p.service_status,
        "noticeText": p.notice_text,
        "leadCaptureEnabled": p.lead_capture_enabled,
        "siteKey": p.site.site_key,
        "siteName": p.site.name,
        "themeColor": brand_color,
        "chatMode": p.site.chat_mode,
        "welcome": p.site.welcome,
        "quickPrompts": p.site.quick_prompts,
        "marketingConfig": p.site.marketing_config,
        "chatPageConfig": chat_page_cfg,
        "sidebarFaqs": p.site.sidebar_faqs,
        "context": {
            "fromUrl": sanitize_safe_http_url(p.from_url),
            "fromTitle": js_slice(p.from_title, 120),
            "visitorUid": js_slice(p.initial_visitor_uid, 120),
            "entryChannel": normalize_entry_channel(Some(p.entry_channel)),
            "prefill": js_slice(p.prefill, 300),
            "hadTicket": p.had_ticket,
        },
        "handoffConversation": p.handoff_conversation,
        "handoffUser": p.handoff_user,
    });

    let page_title = cfg
        .get("pageTitle")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{} - 在线咨询", p.site.name));
    let logo_url = cfg.get("logoUrl").and_then(|v| v.as_str()).unwrap_or("");
    let favicon_link = if logo_url.is_empty() {
        String::new()
    } else {
        format!("<link rel=\"icon\" href=\"{}\" />", escape_html(logo_url))
    };
    let layout_class = if cfg.get("layoutMode").and_then(|v| v.as_str()) == Some("fullscreen") {
        "is-fullscreen"
    } else {
        "is-centered"
    };
    let enc_ver = js_encode_uri_component(p.release_ver);

    let mut out = String::new();
    out.push_str("<!doctype html>\n<html lang=\"zh-CN\">\n  <head>\n    <meta charset=\"UTF-8\" />\n    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0, viewport-fit=cover\" />\n    <meta name=\"robots\" content=\"noindex, nofollow\" />\n");
    out.push_str(&format!("    <title>{}</title>\n", escape_html(&page_title)));
    out.push_str(&format!("    {favicon_link}\n"));
    out.push_str(&format!(
        "    <link rel=\"stylesheet\" href=\"/widget/chat-page.css?v={enc_ver}\" />\n"
    ));
    out.push_str("    <style>\n      :root {\n");
    out.push_str(&format!("        --od-brand: {};\n", escape_html(&brand_color)));
    out.push_str("      }\n    </style>\n  </head>\n");
    out.push_str(&format!(
        "  <body class=\"od-chat-body {layout_class}\">\n    <div id=\"od-chat-root\" class=\"od-chat-mount\">\n      <div class=\"od-boot-loading\">\n        <div class=\"od-boot-spinner\"></div>\n        <span>正在连接 {} 专属顾问…</span>\n      </div>\n    </div>\n",
        escape_html(&p.site.name)
    ));
    out.push_str("    <script>\n");
    out.push_str(&format!(
        "      window.__SMART_CHAT_BOOT__ = {};\n",
        safe_json_for_script_tag(&boot)
    ));
    out.push_str("    </script>\n");
    out.push_str(&format!(
        "    <script src=\"/widget/chat-page.js?v={enc_ver}\" defer></script>\n  </body>\n</html>"
    ));
    out
}

/// Mirrors ChatPageService.renderUnavailableHtml().
pub fn render_unavailable_html(title: &str, heading: &str, message: &str, brand_color: &str, hotline: &str) -> String {
    let color = if brand_color.is_empty() { "#0F62FE" } else { brand_color };
    let hotline_part = if hotline.is_empty() {
        String::new()
    } else {
        let tel: String = hotline.chars().filter(|c| !c.is_whitespace()).collect();
        format!(
            "<a class=\"hotline\" href=\"tel:{}\">咨询热线：{}</a>",
            escape_html(&tel),
            escape_html(hotline)
        )
    };
    let hotline_line = if hotline_part.is_empty() {
        String::new()
    } else {
        format!("      {hotline_part}\n")
    };
    let mut out = String::new();
    out.push_str("<!doctype html>\n<html lang=\"zh-CN\">\n  <head>\n    <meta charset=\"UTF-8\" />\n    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\" />\n    <meta name=\"robots\" content=\"noindex, nofollow\" />\n");
    out.push_str(&format!("    <title>{}</title>\n", escape_html(title)));
    out.push_str("    <style>\n      *{box-sizing:border-box;}\n      body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;padding:24px;background:#F1F5F9;font-family:-apple-system,BlinkMacSystemFont,\"PingFang SC\",\"Microsoft YaHei\",Inter,sans-serif;color:#0F172A;}\n      .card{max-width:460px;width:100%;background:#fff;border-radius:18px;padding:34px 28px;text-align:center;box-shadow:0 20px 50px rgba(15,23,42,.10);border:1px solid rgba(15,23,42,.06);}\n");
    out.push_str(&format!(
        "      .dot{{width:52px;height:52px;border-radius:16px;margin:0 auto 16px;background:{};color:#fff;display:flex;align-items:center;justify-content:center;font-size:22px;font-weight:700;}}\n",
        escape_html(color)
    ));
    out.push_str("      h1{margin:0 0 10px;font-size:20px;line-height:1.35;}\n      p{margin:0;font-size:14px;line-height:1.7;color:#475569;}\n");
    out.push_str(&format!(
        "      .hotline{{margin-top:18px;display:inline-flex;align-items:center;gap:8px;padding:9px 18px;border-radius:999px;background:#F8FAFC;border:1px solid #E2E8F0;color:{};font-weight:700;text-decoration:none;font-size:15px;}}\n",
        escape_html(color)
    ));
    out.push_str("    </style>\n  </head>\n  <body>\n    <div class=\"card\">\n      <div class=\"dot\">AI</div>\n");
    out.push_str(&format!("      <h1>{}</h1>\n", escape_html(heading)));
    out.push_str(&format!("      <p>{}</p>\n", escape_html(message)));
    out.push_str(&hotline_line);
    out.push_str("    </div>\n  </body>\n</html>");
    out
}

fn html_response(status: u16, body: String) -> Response {
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
    h.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    resp
}

/// Shared implementation of renderStandalonePage (used by /chat/:siteKey and
/// the chat-domain branch of /_portal).
pub async fn render_standalone_page(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    site_key: &str,
    mode: &str,
    query: &HashMap<String, String>,
) -> Response {
    let raw_proto = {
        let v = header_first(headers, "x-forwarded-proto");
        if v.is_empty() { "http".to_string() } else { v }
    };
    let proto = if raw_proto == "https" { "https" } else { "http" };
    let mut host = header_first(headers, "x-forwarded-host");
    if host.is_empty() {
        host = header_first(headers, "host");
    }
    if host.is_empty() {
        host = "127.0.0.1:8788".to_string();
    }
    let origin = format!("{proto}://{host}");

    let Some(loaded) = load_site_for_chat_page(state, site_key, &origin).await else {
        let mut resp = (
            StatusCode::NOT_FOUND,
            Json(json!({"statusCode": 404, "message": "Site not found"})),
        )
            .into_response();
        resp.headers_mut()
            .insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
        return resp;
    };
    let site = &loaded.site;
    let cfg = &site.chat_page_config;
    let cfg_str = |key: &str| -> String {
        cfg.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let cfg_bool = |key: &str| -> bool {
        cfg.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
    };
    let header_color = cfg_str("headerColor");
    let brand_color = if !header_color.is_empty() {
        header_color.clone()
    } else if !site.theme_color.is_empty() {
        site.theme_color.clone()
    } else {
        "#0F62FE".to_string()
    };
    let hotline = cfg_str("hotlinePhone");

    if site.status == "paused" {
        let html = render_unavailable_html(
            &format!("{} - 客服暂休", site.name),
            &format!("{}在线客服当前暂休", site.name),
            "当前站点在线咨询服务已暂停，请稍后再试或直接拨打官方服务热线联系我们。",
            &brand_color,
            &hotline,
        );
        return html_response(503, html);
    }
    if !cfg_bool("enabled") {
        let html = render_unavailable_html(
            &format!("{} - 独立对话页未开启", site.name),
            "独立对话页尚未开启",
            "该站点暂未开放独立客服对话页面，请返回官网通过悬浮客服联系我们。",
            &brand_color,
            &hotline,
        );
        return html_response(404, html);
    }

    let get_q = |k: &str| -> String {
        query
            .get(k)
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
    };

    if mode == "platform_path" {
        let has_primary = site.primary_chat_domain.is_some();
        let force_primary = cfg_bool("forcePrimaryDomain");
        let allow_platform = cfg_bool("allowPlatformPathAccess");
        if has_primary && (force_primary || !allow_platform) {
            let primary = site.primary_chat_domain.as_ref().unwrap();
            let protocol = primary.get("protocol").and_then(|v| v.as_str()).unwrap_or("https");
            let domain = primary.get("domain").and_then(|v| v.as_str()).unwrap_or("");
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for key in ["from", "title", "vid", "entry", "q", "ticket"] {
                if let Some(val) = query.get(key) {
                    if !val.is_empty() {
                        ser.append_pair(key, val);
                    }
                }
            }
            let qs = ser.finish();
            let target = if qs.is_empty() {
                format!("{protocol}://{domain}/")
            } else {
                format!("{protocol}://{domain}/?{qs}")
            };
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            let h = resp.headers_mut();
            h.insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
            h.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("no-cache, no-store, must-revalidate"),
            );
            if let Ok(hv) = HeaderValue::from_str(&target) {
                h.insert(LOCATION, hv);
            }
            return resp;
        }
        if !allow_platform {
            let html = render_unavailable_html(
                &format!("{} - 页面不可访问", site.name),
                "请通过专属客服域名访问",
                "该站点已关闭默认路径访问，请通过官方指定客服入口进入。",
                &brand_color,
                &hotline,
            );
            return html_response(404, html);
        }
    }

    // Consume one-time handoff ticket if provided.
    let ticket_arg = query.get("ticket").cloned().filter(|s| !s.is_empty());
    let had_ticket = ticket_arg.is_some();
    let ticket_data = if let Some(mut redis) = state.redis.clone() {
        consume_handoff_ticket(&mut redis, ticket_arg.as_deref(), &site.site_key).await
    } else {
        None
    };

    let crypto = Crypto::new(
        state.cfg.master_key,
        &state.cfg.jwt_secret,
        &Crypto::resolve_sync_secret(&state.cfg.jwt_secret),
    );
    let referer = headers
        .get("referer")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let t_nonempty = |v: Option<&str>| -> Option<String> {
        v.filter(|s| !s.is_empty()).map(|s| s.to_string())
    };
    let raw_from = t_nonempty(ticket_data.as_ref().and_then(|t| t.from_url.as_deref()))
        .or_else(|| t_nonempty(query.get("from").map(|s| s.as_str())))
        .or_else(|| t_nonempty(Some(referer.as_str())))
        .unwrap_or_default();
    let from_url = sanitize_safe_http_url(&raw_from);
    let from_title = t_nonempty(ticket_data.as_ref().and_then(|t| t.from_title.as_deref()))
        .or_else(|| t_nonempty(query.get("title").map(|s| s.as_str())))
        .unwrap_or_default();
    let initial_visitor_uid = t_nonempty(ticket_data.as_ref().and_then(|t| t.visitor_uid.as_deref()))
        .or_else(|| t_nonempty(query.get("vid").map(|s| s.as_str())))
        .unwrap_or_default();
    let prefill = t_nonempty(ticket_data.as_ref().and_then(|t| t.prefill.as_deref()))
        .or_else(|| t_nonempty(query.get("q").map(|s| s.as_str())))
        .unwrap_or_default();
    let entry_channel = if let Some(ec) = t_nonempty(ticket_data.as_ref().and_then(|t| t.entry_channel.as_deref())) {
        normalize_entry_channel(Some(ec.as_str())).to_string()
    } else if let Some(ec) = t_nonempty(query.get("entry").map(|s| s.as_str())) {
        normalize_entry_channel(Some(ec.as_str())).to_string()
    } else {
        "standalone_direct".to_string()
    };

    let handoff_conversation: Value = match ticket_data
        .as_ref()
        .and_then(|t| t.conversation_id.as_deref())
        .filter(|s| !s.is_empty())
    {
        Some(cid) => {
            load_handoff_conversation(
                &state.db,
                &crypto,
                &site.tenant_id,
                &site.id,
                &site.site_key,
                cid,
                ticket_data.as_ref().and_then(|t| t.visitor_uid.as_deref()),
            )
            .await
            .unwrap_or(Value::Null)
        }
        None => Value::Null,
    };

    let handoff_user: Value = match &ticket_data {
        Some(t)
            if t_nonempty(t.external_user_id.as_deref()).is_some()
                || t_nonempty(t.visitor_name.as_deref()).is_some()
                || t_nonempty(t.visitor_email.as_deref()).is_some() =>
        {
            let mut obj = Map::new();
            if let Some(ext) = t_nonempty(t.external_user_id.as_deref()) {
                obj.insert("externalUserId".into(), json!(ext));
            }
            if let Some(n) = t_nonempty(t.visitor_name.as_deref()) {
                obj.insert("name".into(), json!(n));
            }
            if let Some(e) = t_nonempty(t.visitor_email.as_deref()) {
                obj.insert("email".into(), json!(e));
            }
            obj.insert("hmacVerified".into(), json!(t.hmac_verified));
            if t.hmac_verified {
                if let Some(ext) = t_nonempty(t.external_user_id.as_deref()) {
                    let token = crypto.sign_handoff_auth_token(&site.site_key, &ext, 7200);
                    obj.insert("authToken".into(), json!(token));
                }
            }
            Value::Object(obj)
        }
        _ => Value::Null,
    };

    let release_ver = get_widget_release_version(state);
    let api_base = format!("{origin}/api/v1");
    let platform_settings = crate::billing::platform_settings(&state.db).await;
    let service_status_s =
        crate::billing::evaluate_service_status(&state.db, &site.tenant_id).await;
    let ai_enabled = service_status_s == "ok";
    let notice_text = if ai_enabled {
        String::new()
    } else if service_status_s == "suspended" {
        crate::billing::setting_str(
            &platform_settings,
            "suspendedNoticeTextPlatform",
            "在线客服暂时停服，请通过官方热线联系我们。",
        )
        .to_string()
    } else {
        crate::billing::setting_str(
            &platform_settings,
            "suspendedNoticeText",
            "智能客服暂时停服，您可以留下联系方式，我们会尽快与您联系。",
        )
        .to_string()
    };
    let lead_capture_enabled = crate::billing::setting_bool(
        &platform_settings,
        "leadCaptureWhenSuspended",
        true,
    );
    let html = render_chat_page_html(&RenderChatPageParams {
        site,
        platform: &loaded.platform,
        ai_enabled,
        service_status: service_status_s.as_str(),
        notice_text: notice_text.as_str(),
        lead_capture_enabled,
        api_base: &api_base,
        from_url: &from_url,
        from_title: &from_title,
        initial_visitor_uid: &initial_visitor_uid,
        entry_channel: &entry_channel,
        prefill: &prefill,
        handoff_conversation,
        handoff_user,
        had_ticket,
        release_ver: &release_ver,
    });
    html_response(200, html)
}

/// GET /chat/:siteKey
pub async fn render_platform_chat_page(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(site_key): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    render_standalone_page(&state, &headers, &site_key, "platform_path", &q).await
}

// keep unused uri type import
#[allow(dead_code)]
fn _keep(_uri: Option<Uri>) {}
