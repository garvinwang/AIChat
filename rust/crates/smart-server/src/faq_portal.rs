//! Port of apps/api/src/modules/faq-portal-render.service.ts.

use crate::faq_engine::{compile_theme_from_dir, render_theme_page};
use crate::faq_markdown::{escape_html, render_safe_markdown_with_toc};
use crate::tenant::platform_tenant_id;
use crate::faq_portal_config::{
    build_redirect_target_url, is_redirect_self_loop, is_valid_theme_key, normalize_platform_faq_settings,
    normalize_site_faq_config, sanitize_hex_color, strip_port_from_host, FullFaqSettings, SiteFaqConfig,
    SiteFaqDomainInfo,
};
use crate::state::AppState;
use crate::util::{js_encode_uri_component, js_or, js_slice};
use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub const FEEDBACK_API_BASE: &str = "/api/v1/public/faqs";

#[derive(Clone, Debug)]
pub struct PortalRequestMeta {
    pub mode: String,
    pub host: String,
    pub protocol: String,
    pub request_path: String,
    pub query_string: String,
}

#[derive(Clone)]
pub struct PortalSiteRecord {
    pub id: String,
    pub tenant_id: String,
    pub site_key: String,
    pub name: String,
    pub short_name: String,
    pub status: String,
    pub theme_color: String,
    pub primary_allowed_domain: String,
    pub faq_config: SiteFaqConfig,
    pub domains: Vec<SiteFaqDomainInfo>,
    pub primary_domain: Option<SiteFaqDomainInfo>,
}

pub enum PortalOutcome {
    Html { status: u16, html: String, noindex: bool },
    Redirect { status: u16, location: String },
    NotFound { message: String },
}

fn iso_ms(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn now_iso() -> String {
    iso_ms(Utc::now())
}

fn year_now() -> i32 {
    Utc::now().year()
}

fn row_iso(row: &sqlx::postgres::PgRow, col: &str) -> String {
    row.try_get::<Option<DateTime<Utc>>, _>(col)
        .ok()
        .flatten()
        .map(iso_ms)
        .unwrap_or_else(now_iso)
}

fn format_domain_row(r: &sqlx::postgres::PgRow) -> SiteFaqDomainInfo {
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
    let last_checked_at: Option<DateTime<Utc>> = r.try_get("last_checked_at").ok().flatten();
    SiteFaqDomainInfo {
        id: r.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
        site_id: r.try_get::<Uuid, _>("site_id").map(|u| u.to_string()).unwrap_or_default(),
        domain: r.try_get::<String, _>("domain").unwrap_or_default(),
        is_primary: r.try_get::<bool, _>("is_primary").unwrap_or(false),
        protocol: protocol.to_string(),
        verification_status: verification_status.to_string(),
        dns_record_type: dns_record_type.to_string(),
        resolved_targets: r.try_get::<Vec<String>, _>("resolved_targets").unwrap_or_default(),
        last_checked_at: last_checked_at.map(iso_ms),
        last_error: r.try_get::<Option<String>, _>("last_error").ok().flatten(),
        created_at: row_iso(r, "created_at"),
        updated_at: row_iso(r, "updated_at"),
    }
}

pub async fn get_platform_settings(state: &AppState) -> Result<FullFaqSettings, String> {
    let val: Option<Value> =
        sqlx::query_scalar("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
            .bind(platform_tenant_id())
            .fetch_optional(&state.db)
            .await
            .map_err(|e| e.to_string())?;
    Ok(normalize_platform_faq_settings(val.as_ref()))
}

pub async fn load_all_sites(
    state: &AppState,
    platform: &FullFaqSettings,
    tenant_id: &str,
) -> Result<Vec<PortalSiteRecord>, String> {
    let site_rows = sqlx::query(
        "SELECT id, tenant_id, site_key, name, status, allowed_domains, theme_json, faq_config_json
         FROM sites WHERE tenant_id = $1::uuid ORDER BY is_demo ASC, created_at ASC",
    )
    .bind(tenant_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    let domain_rows = sqlx::query(
        "SELECT * FROM site_faq_domains WHERE tenant_id = $1::uuid ORDER BY is_primary DESC, created_at ASC",
    )
    .bind(tenant_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;

    let mut dom_map: HashMap<String, Vec<SiteFaqDomainInfo>> = HashMap::new();
    for r in &domain_rows {
        let info = format_domain_row(r);
        dom_map.entry(info.site_id.clone()).or_default().push(info);
    }

    let mut out = Vec::new();
    for r in &site_rows {
        let sid: Uuid = r.try_get("id").map_err(|e| e.to_string())?;
        let sid_s = sid.to_string();
        let name: String = r.try_get("name").unwrap_or_default();
        let theme: Value = r
            .try_get::<Option<Value>, _>("theme_json")
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let allowed: Vec<String> = r.try_get("allowed_domains").unwrap_or_default();
        let domains = dom_map.get(&sid_s).cloned().unwrap_or_default();
        let primary_domain = domains
            .iter()
            .find(|d| d.is_primary)
            .cloned()
            .or_else(|| domains.first().cloned());
        let theme_obj = theme.as_object();
        let short_name = theme_obj
            .map(|o| js_or(o.get("shortName"), &name))
            .unwrap_or_else(|| name.clone());
        let theme_color = theme_obj
            .map(|o| js_or(o.get("themeColor"), "#0F62FE"))
            .unwrap_or_else(|| "#0F62FE".to_string());
        let primary_allowed = allowed.first().cloned().unwrap_or_default();
        let faq_config_json: Option<Value> = r.try_get("faq_config_json").ok();
        let faq_config = normalize_site_faq_config(
            faq_config_json.as_ref(),
            &name,
            &primary_allowed,
            &platform.default_theme_key,
        );
        out.push(PortalSiteRecord {
            id: sid_s,
            tenant_id: r
                .try_get::<Uuid, _>("tenant_id")
                .map(|u| u.to_string())
                .unwrap_or_default(),
            site_key: r.try_get::<String, _>("site_key").unwrap_or_default(),
            name,
            short_name,
            status: r
                .try_get::<Option<String>, _>("status")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "active".to_string()),
            theme_color,
            primary_allowed_domain: primary_allowed,
            faq_config,
            domains,
            primary_domain,
        });
    }
    Ok(out)
}

pub async fn resolve_site_by_host(
    state: &AppState,
    raw_host: &str,
) -> Result<Option<(PortalSiteRecord, SiteFaqDomainInfo, FullFaqSettings)>, String> {
    let clean_host = strip_port_from_host(raw_host);
    if clean_host.is_empty() {
        return Ok(None);
    }
    let cache_key = format!("faq:domain:{clean_host}");
    let mut site_id: Option<String> = None;
    if let Some(mut redis) = state.redis.clone() {
        if let Ok(Some(cached)) = redis::cmd("GET")
            .arg(&cache_key)
            .query_async::<Option<String>>(&mut redis)
            .await
        {
            if cached == "__NONE__" {
                return Ok(None);
            }
            if !cached.is_empty() {
                site_id = Some(cached);
            }
        }
    }
    if site_id.is_none() {
        let found: Option<Uuid> = sqlx::query_scalar(
            "SELECT site_id FROM site_faq_domains WHERE domain = $1 LIMIT 1",
        )
        .bind(&clean_host)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        site_id = found.map(|u| u.to_string());
        if let Some(mut redis) = state.redis.clone() {
            let val = site_id.clone().unwrap_or_else(|| "__NONE__".to_string());
            let ex: i64 = if site_id.is_some() { 30 } else { 10 };
            let _: Result<String, _> = redis::cmd("SET")
                .arg(&cache_key)
                .arg(val)
                .arg("EX")
                .arg(ex)
                .query_async(&mut redis)
                .await;
        }
        if site_id.is_none() {
            return Ok(None);
        }
    }
    let platform = get_platform_settings(state).await?;
    let site_tenant: Option<Uuid> = match site_id.as_deref() {
        Some(sid) => sqlx::query_scalar("SELECT tenant_id FROM sites WHERE id = $1::uuid")
            .bind(sid)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let Some(site_tenant) = site_tenant else {
        return Ok(None);
    };
    let sites = load_all_sites(state, &platform, &site_tenant.to_string()).await?;
    let Some(site) = sites.into_iter().find(|s| Some(&s.id) == site_id.as_ref()) else {
        return Ok(None);
    };
    let matched_domain = site
        .domains
        .iter()
        .find(|d| d.domain == clean_host)
        .cloned()
        .or_else(|| site.primary_domain.clone());
    let Some(matched_domain) = matched_domain else {
        return Ok(None);
    };
    Ok(Some((site, matched_domain, platform)))
}

pub async fn is_custom_domain_allowed_for_tls(state: &AppState, raw_domain: &str) -> bool {
    let clean = strip_port_from_host(raw_domain);
    if clean.is_empty() {
        return false;
    }
    let res: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM site_faq_domains d
         JOIN sites s ON s.id = d.site_id
         WHERE d.domain = $1
         UNION ALL
         SELECT 1 FROM site_chat_domains cd
         JOIN sites s ON s.id = cd.site_id
         WHERE cd.domain = $1
         LIMIT 1",
    )
    .bind(&clean)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();
    res.is_some()
}

fn build_paths(
    req_meta: &PortalRequestMeta,
    site: Option<&PortalSiteRecord>,
    theme_key: &str,
    release_no: &str,
) -> Value {
    let custom = req_meta.mode == "custom_domain";
    let base_path = if custom {
        String::new()
    } else if let Some(s) = site {
        format!("/faq/site/{}", js_encode_uri_component(&s.site_key))
    } else {
        "/faq".to_string()
    };
    let home = if base_path.is_empty() { "/".to_string() } else { base_path.clone() };
    let sitemap = if custom {
        "/sitemap.xml".to_string()
    } else if let Some(s) = site {
        format!("/faq/site/{}/sitemap.xml", js_encode_uri_component(&s.site_key))
    } else {
        "/sitemap-faq.xml".to_string()
    };
    json!({
        "mode": req_meta.mode,
        "basePath": base_path,
        "home": home,
        "list": format!("{base_path}/list"),
        "sitemap": sitemap,
        "assetBase": format!("/faq-assets/{theme_key}"),
        "assetVersion": release_no,
        "feedbackApiBase": FEEDBACK_API_BASE,
        "widgetScriptUrl": "/widget/smart.js",
    })
}

fn build_origin(req_meta: &PortalRequestMeta, site: Option<&PortalSiteRecord>) -> String {
    if req_meta.mode == "custom_domain" {
        return format!("{}://{}", req_meta.protocol, req_meta.host);
    }
    if let (Some(s), Some(pd)) = (site, site.and_then(|s| s.primary_domain.as_ref())) {
        if s.faq_config.force_primary_domain {
            return format!("{}://{}", pd.protocol, pd.domain);
        }
    }
    format!("{}://{}", req_meta.protocol, req_meta.host)
}

fn build_site_view(req_meta: &PortalRequestMeta, site: Option<&PortalSiteRecord>) -> Value {
    let Some(site) = site else {
        return json!({
            "id": null,
            "siteKey": null,
            "name": "客服系统",
            "shortName": "AIChat",
            "portalTitle": "客服系统 · 帮助中心",
            "portalSubtitle": "多站点官方常见问题与权威操作指南，由 客服系统（AIChat）持续维护更新",
            "themeColor": "#0F62FE",
            "logoUrl": "",
            "faviconUrl": "",
            "homeUrl": "",
            "footerText": format!("© {} 客服系统 (AIChat) · 自进化 FAQ 帮助中心", year_now()),
            "headerLinks": [],
            "embedWidget": false,
            "isGlobalHub": true,
            "isCustomDomain": false,
            "primaryDomain": null,
        });
    };
    let header_links: Vec<Value> = site
        .faq_config
        .header_links
        .iter()
        .map(|l| json!({"label": l.label, "url": l.url, "external": l.external}))
        .collect();
    json!({
        "id": site.id,
        "siteKey": site.site_key,
        "name": site.name,
        "shortName": site.short_name,
        "portalTitle": site.faq_config.portal_title,
        "portalSubtitle": site.faq_config.portal_subtitle,
        "themeColor": site.theme_color,
        "logoUrl": site.faq_config.logo_url,
        "faviconUrl": site.faq_config.favicon_url,
        "homeUrl": site.faq_config.home_url,
        "footerText": site.faq_config.footer_text,
        "headerLinks": header_links,
        "embedWidget": site.faq_config.embed_widget,
        "isGlobalHub": false,
        "isCustomDomain": req_meta.mode == "custom_domain",
        "primaryDomain": site.primary_domain.as_ref().map(|d| d.domain.clone()),
    })
}

pub fn build_disabled_outcome(
    state: &AppState,
    req_meta: &PortalRequestMeta,
    site: Option<&PortalSiteRecord>,
    action: &str,
    redirect_url: &str,
    redirect_status: u16,
    preserve_path: bool,
    theme_key: &str,
) -> PortalOutcome {
    if action == "redirect" && !redirect_url.is_empty() {
        if !is_redirect_self_loop(redirect_url, &req_meta.host, &req_meta.request_path, preserve_path) {
            let site_prefix = site
                .map(|s| format!("/faq/site/{}", s.site_key))
                .unwrap_or_default();
            let mapped_path = if req_meta.mode == "site_path"
                && !site_prefix.is_empty()
                && req_meta.request_path.starts_with(&site_prefix)
            {
                let rest = &req_meta.request_path[site_prefix.len()..];
                if rest.is_empty() { "/".to_string() } else { rest.to_string() }
            } else {
                req_meta.request_path.clone()
            };
            let location = build_redirect_target_url(redirect_url, &mapped_path, &req_meta.query_string, preserve_path);
            return PortalOutcome::Redirect {
                status: redirect_status,
                location,
            };
        }
    }
    if action == "maintenance" {
        let site_view = build_site_view(req_meta, site);
        let paths = build_paths(req_meta, site, theme_key, "1");
        let ctx = json!({
            "pageType": "unavailable",
            "themeKey": theme_key,
            "releaseNo": "1",
            "site": site_view,
            "paths": paths,
            "seo": {
                "title": format!("帮助中心暂未开放 - {}", site_view["name"].as_str().unwrap_or("")),
                "description": "当前帮助中心正在维护或暂未对外开放",
                "keywords": [],
                "canonicalUrl": format!("{}://{}{}", req_meta.protocol, req_meta.host, req_meta.request_path),
                "robots": "noindex,nofollow",
                "ogType": "website",
                "jsonLd": [],
            },
            "customCss": site.map(|s| s.faq_config.custom_css.clone()).unwrap_or_default(),
            "nowYear": year_now(),
            "unavailable": {
                "headline": "帮助中心暂未开放",
                "message": "当前站点暂未开启在线 FAQ 帮助中心或正在维护升级中，请返回官网获取支持。",
                "homeUrl": site_view["homeUrl"].as_str().unwrap_or(""),
                "homeLabel": if site_view["homeUrl"].as_str().unwrap_or("").is_empty() { "" } else { "返回官网" },
            },
        });
        return PortalOutcome::Html {
            status: 503,
            html: render_with_fallback(state, theme_key, &ctx),
            noindex: true,
        };
    }
    PortalOutcome::NotFound {
        message: "FAQ portal is disabled".to_string(),
    }
}

pub fn evaluate_access(
    state: &AppState,
    req_meta: &PortalRequestMeta,
    platform: &FullFaqSettings,
    site: Option<&PortalSiteRecord>,
    sub_path_for_primary_redirect: &str,
) -> Option<PortalOutcome> {
    let theme_key = site
        .map(|s| s.faq_config.theme_key.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if platform.default_theme_key.is_empty() {
                "default".to_string()
            } else {
                platform.default_theme_key.clone()
            }
        });

    if !platform.module_enabled || !platform.public_portal_enabled {
        return Some(build_disabled_outcome(
            state,
            req_meta,
            site,
            &platform.disabled_portal_action,
            &platform.disabled_redirect_url,
            platform.disabled_redirect_status,
            false,
            &theme_key,
        ));
    }
    if req_meta.mode == "global_hub" && !platform.global_hub_enabled {
        return Some(build_disabled_outcome(
            state,
            req_meta,
            None,
            &platform.disabled_portal_action,
            &platform.disabled_redirect_url,
            platform.disabled_redirect_status,
            false,
            &theme_key,
        ));
    }
    if let Some(s) = site {
        if s.status == "paused" || !s.faq_config.faq_enabled || !s.faq_config.portal_enabled {
            return Some(build_disabled_outcome(
                state,
                req_meta,
                Some(s),
                &s.faq_config.disabled_action,
                &s.faq_config.redirect_url,
                s.faq_config.redirect_status,
                s.faq_config.preserve_path_on_redirect,
                &theme_key,
            ));
        }
        let primary = s.primary_domain.as_ref();
        let req_clean_host = strip_port_from_host(&req_meta.host);
        if req_meta.mode == "site_path" && !s.faq_config.allow_default_path_access {
            if let Some(p) = primary {
                if s.faq_config.force_primary_domain {
                    let qs = if req_meta.query_string.is_empty() {
                        String::new()
                    } else {
                        format!("?{}", req_meta.query_string)
                    };
                    return Some(PortalOutcome::Redirect {
                        status: 301,
                        location: format!("{}://{}{}{}", p.protocol, p.domain, sub_path_for_primary_redirect, qs),
                    });
                }
            }
            return Some(PortalOutcome::NotFound {
                message: "Default path access is disabled for this site".to_string(),
            });
        }
        if let Some(p) = primary {
            if s.faq_config.force_primary_domain && req_clean_host != p.domain {
                let qs = if req_meta.query_string.is_empty() {
                    String::new()
                } else {
                    format!("?{}", req_meta.query_string)
                };
                return Some(PortalOutcome::Redirect {
                    status: 301,
                    location: format!("{}://{}{}{}", p.protocol, p.domain, sub_path_for_primary_redirect, qs),
                });
            }
        }
    }
    None
}

// ---- Theme resolution / render ----

fn repo_root() -> std::path::PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if cwd.join("docker-compose.yml").exists() {
        return cwd;
    }
    if let Some(parent) = cwd.parent() {
        if parent.join("docker-compose.yml").exists() {
            return parent.to_path_buf();
        }
    }
    cwd
}

fn releases_root(state: &AppState) -> std::path::PathBuf {
    let p = std::path::PathBuf::from(&state.cfg.releases_dir);
    if p.is_absolute() {
        p
    } else {
        repo_root().join(p)
    }
}

fn resolve_theme_dir(state: &AppState, requested_key: &str) -> Option<(std::path::PathBuf, String, String)> {
    let safe_key = if is_valid_theme_key(requested_key) { requested_key } else { "default" };
    let releases = releases_root(state);
    let repo = repo_root();
    let candidates: Vec<(std::path::PathBuf, String)> = vec![
        (releases.join("faq-portal").join(safe_key).join("current"), safe_key.to_string()),
        (releases.join("faq-portal").join("default").join("current"), "default".to_string()),
        (repo.join("apps/faq-portal/dist/themes").join(safe_key), safe_key.to_string()),
        (repo.join("apps/faq-portal/themes").join(safe_key), safe_key.to_string()),
        (repo.join("apps/faq-portal/dist/themes/default"), "default".to_string()),
        (repo.join("apps/faq-portal/themes/default"), "default".to_string()),
    ];
    for (dir, key) in candidates {
        if dir.join("layout.hbs").exists() {
            let mut release_no = "BUILTIN-1".to_string();
            let meta_path = dir.join("release-meta.json");
            if let Ok(s) = std::fs::read_to_string(&meta_path) {
                if let Ok(v) = serde_json::from_str::<Value>(&s) {
                    if let Some(rn) = v.get("releaseNo").and_then(|x| x.as_str()) {
                        if !rn.is_empty() {
                            release_no = rn.to_string();
                        }
                    }
                }
            }
            return Some((dir, key, release_no));
        }
    }
    None
}

fn minimal_fallback_html(ctx: &Value) -> String {
    let title = ctx.pointer("/seo/title").and_then(|v| v.as_str()).unwrap_or("");
    let desc = ctx.pointer("/seo/description").and_then(|v| v.as_str()).unwrap_or("");
    let robots = ctx.pointer("/seo/robots").and_then(|v| v.as_str()).unwrap_or("");
    format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"/><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"/><title>{}</title><meta name=\"description\" content=\"{}\"/><meta name=\"robots\" content=\"{}\"/></head><body style=\"font-family:sans-serif;max-width:860px;margin:40px auto;padding:0 20px;line-height:1.7\"><h1>{}</h1><p>{}</p></body></html>",
        escape_html(title),
        escape_html(desc),
        escape_html(robots),
        escape_html(title),
        escape_html(desc)
    )
}

fn render_with_fallback(state: &AppState, theme_key: &str, ctx: &Value) -> String {
    fn try_render(state: &AppState, key: &str, ctx: &Value) -> Option<String> {
        let (dir, resolved_key, release_no) = resolve_theme_dir(state, key)?;
        let bundle = match compile_theme_from_dir(&dir) {
            Ok(b) => b,
            Err(err) => {
                tracing::warn!(%err, theme = key, "failed to compile faq theme");
                return None;
            }
        };
        let mut ctx2 = ctx.clone();
        if let Some(obj) = ctx2.as_object_mut() {
            obj.insert("themeKey".into(), json!(resolved_key));
            obj.insert("releaseNo".into(), json!(release_no));
            if let Some(paths) = obj.get_mut("paths").and_then(|p| p.as_object_mut()) {
                paths.insert("assetBase".into(), json!(format!("/faq-assets/{resolved_key}")));
                paths.insert("assetVersion".into(), json!(release_no));
            }
        }
        match render_theme_page(&bundle, &ctx2) {
            Ok(html) => Some(html),
            Err(err) => {
                tracing::warn!(%err, theme = key, "faq theme render error");
                None
            }
        }
    }
    let safe_key = if is_valid_theme_key(theme_key) { theme_key } else { "default" };
    if let Some(html) = try_render(state, safe_key, ctx) {
        return html;
    }
    if safe_key != "default" {
        if let Some(html) = try_render(state, "default", ctx) {
            return html;
        }
    }
    minimal_fallback_html(ctx)
}

// ---- FAQ scope SQL helpers ----

fn faq_scope_clause(site: Option<&PortalSiteRecord>, params_len: &mut usize, include_leading_and: bool) -> String {
    let Some(site) = site else {
        return String::new();
    };
    *params_len += 1;
    let n = *params_len;
    let clause = if site.faq_config.include_global_faqs {
        format!("(site_id = ${n} OR site_id IS NULL)")
    } else {
        format!("site_id = ${n}")
    };
    if include_leading_and {
        format!(" AND {clause}")
    } else {
        clause
    }
}

fn map_faq_row_to_card(
    row: &sqlx::postgres::PgRow,
    site_map: &HashMap<String, PortalSiteRecord>,
    base_path: &str,
) -> Value {
    let site_id: Option<Uuid> = row.try_get("site_id").ok().flatten();
    let s_meta = site_id.and_then(|sid| site_map.get(&sid.to_string()));
    let category = {
        let c: String = row.try_get("category").unwrap_or_default();
        if c.is_empty() { "常见问题".to_string() } else { c }
    };
    let updated_iso = row_iso(row, "updated_at");
    let clean_base = base_path.trim_end_matches('/');
    let slug: String = row.try_get("slug").unwrap_or_default();
    let question: String = row.try_get("question").unwrap_or_default();
    let answer_md: String = row.try_get("answer_md").unwrap_or_default();
    let summary_raw: String = row.try_get("summary").unwrap_or_default();
    let summary = if !summary_raw.is_empty() {
        summary_raw
    } else {
        let cleaned = {
            // replace /[#>*`\n]+/g with ' '
            let mut out = String::new();
            let mut in_run = false;
            for ch in answer_md.chars() {
                if matches!(ch, '#' | '>' | '*' | '`' | '\n') {
                    if !in_run {
                        out.push(' ');
                        in_run = true;
                    }
                } else {
                    in_run = false;
                    out.push(ch);
                }
            }
            out.trim().to_string()
        };
        js_slice(&cleaned, 140)
    };
    let keywords: Vec<String> = row
        .try_get::<Vec<String>, _>("keywords")
        .unwrap_or_default()
        .into_iter()
        .take(5)
        .collect();
    let version: i32 = row
        .try_get::<Option<i32>, _>("version")
        .ok()
        .flatten()
        .unwrap_or(1);
    let page_views: i32 = row
        .try_get::<Option<i32>, _>("page_views")
        .ok()
        .flatten()
        .unwrap_or(0);
    let question_hit_count: i32 = row
        .try_get::<Option<i32>, _>("question_hit_count")
        .ok()
        .flatten()
        .unwrap_or(1);
    let helpful_yes: i32 = row
        .try_get::<Option<i32>, _>("helpful_yes")
        .ok()
        .flatten()
        .unwrap_or(0);
    let helpful_no: i32 = row
        .try_get::<Option<i32>, _>("helpful_no")
        .ok()
        .flatten()
        .unwrap_or(0);
    let updated_date = js_slice(&updated_iso, 10);
    let id = row
        .try_get::<Uuid, _>("id")
        .map(|u| u.to_string())
        .unwrap_or_default();
    let site_name = s_meta.map(|s| s.name.clone()).unwrap_or_else(|| "全部站点通用".to_string());
    let site_short_name = s_meta.map(|s| s.short_name.clone()).unwrap_or_else(|| "通用".to_string());
    let site_key = s_meta.map(|s| json!(s.site_key)).unwrap_or(Value::Null);

    json!({
        "id": id,
        "slug": slug,
        "url": format!("{clean_base}/p/{}", js_encode_uri_component(&slug)),
        "question": question,
        "summary": summary,
        "category": category,
        "categoryUrl": format!("{clean_base}/category/{}", js_encode_uri_component(&category)),
        "keywords": keywords,
        "siteName": site_name,
        "siteShortName": site_short_name,
        "siteKey": site_key,
        "version": version,
        "pageViews": page_views,
        "questionHitCount": question_hit_count,
        "helpfulYes": helpful_yes,
        "helpfulNo": helpful_no,
        "updatedAt": updated_iso,
        "updatedDate": updated_date,
    })
}

fn site_map_of(all_sites: &[PortalSiteRecord]) -> HashMap<String, PortalSiteRecord> {
    all_sites.iter().map(|s| (s.id.clone(), s.clone())).collect()
}

// Dynamic SQL params
pub(crate) enum SqlParam {
    S(String),
    U(Uuid),
    I(i64),
}

pub(crate) fn bind_params<'a>(
    mut q: sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments>,
    params: &'a [SqlParam],
) -> sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments> {
    for p in params {
        q = match p {
            SqlParam::S(s) => q.bind(s),
            SqlParam::U(u) => q.bind(*u),
            SqlParam::I(i) => q.bind(*i),
        };
    }
    q
}

// ---- renderHome ----

pub async fn render_home(
    state: &AppState,
    req_meta: &PortalRequestMeta,
    site: Option<&PortalSiteRecord>,
    platform: &FullFaqSettings,
    all_sites: &[PortalSiteRecord],
    skip_access_check: bool,
) -> Result<PortalOutcome, String> {
    let tenant_id = site.map(|s| s.tenant_id.as_str()).unwrap_or(platform_tenant_id());
    if !skip_access_check {
        if let Some(blocked) = evaluate_access(state, req_meta, platform, site, "/") {
            return Ok(blocked);
        }
    }
    let theme_key = site
        .map(|s| s.faq_config.theme_key.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if platform.default_theme_key.is_empty() { "default".into() } else { platform.default_theme_key.clone() }
        });
    let paths = build_paths(req_meta, site, &theme_key, "1");
    let site_view = build_site_view(req_meta, site);
    let origin = build_origin(req_meta, site);
    let site_map = site_map_of(all_sites);

    let mut base_where = "tenant_id = $1::uuid AND status = 'published' AND audience = 'public'".to_string();
    let mut base_params: Vec<SqlParam> = vec![SqlParam::S(tenant_id.to_string())];
    let mut plen = base_params.len();
    base_where.push_str(&faq_scope_clause(site, &mut plen, true));
    if site.is_some() {
        base_params.push(SqlParam::U(Uuid::parse_str(site.unwrap().id.as_str()).map_err(|e| e.to_string())?));
    }

    let cat_sql = format!("SELECT COALESCE(NULLIF(TRIM(category), ''), '常见问题') AS category, COUNT(*)::int AS cnt FROM faq_documents WHERE {base_where} GROUP BY 1 ORDER BY cnt DESC, category ASC");
    let featured_sql = format!("SELECT * FROM faq_documents WHERE {base_where} ORDER BY question_hit_count DESC, page_views DESC, updated_at DESC LIMIT 8");
    let recent_sql = format!("SELECT * FROM faq_documents WHERE {base_where} ORDER BY updated_at DESC LIMIT 6");

    let cat_rows = bind_params(sqlx::query(&cat_sql), &base_params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let featured_rows = bind_params(sqlx::query(&featured_sql), &base_params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let recent_rows = bind_params(sqlx::query(&recent_sql), &base_params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let kw_rows = if let Some(s) = site {
        let sid = Uuid::parse_str(&s.id).map_err(|e| e.to_string())?;
        sqlx::query("SELECT keyword, hit_count FROM business_keywords WHERE tenant_id = $1::uuid AND enabled = TRUE AND (site_id = $2 OR site_id IS NULL) ORDER BY hit_count DESC, updated_at DESC LIMIT 8")
            .bind(tenant_id)
            .bind(sid)
            .fetch_all(&state.db)
            .await
            .map_err(|e| e.to_string())?
    } else {
        sqlx::query("SELECT keyword, hit_count FROM business_keywords WHERE tenant_id = $1::uuid AND enabled = TRUE ORDER BY hit_count DESC, updated_at DESC LIMIT 8")
            .bind(tenant_id)
            .fetch_all(&state.db)
            .await
            .map_err(|e| e.to_string())?
    };

    let clean_base = paths["basePath"].as_str().unwrap_or("").trim_end_matches('/').to_string();
    let mut categories: Vec<Value> = Vec::new();
    let mut total_faqs = 0i64;
    for r in &cat_rows {
        let name = r.try_get::<String, _>("category").unwrap_or_default();
        let cnt = r.try_get::<i32, _>("cnt").unwrap_or(0) as i64;
        total_faqs += cnt;
        categories.push(json!({
            "name": name,
            "count": cnt,
            "url": format!("{clean_base}/category/{}", js_encode_uri_component(&name)),
        }));
    }
    let featured_faqs: Vec<Value> = featured_rows
        .iter()
        .map(|r| map_faq_row_to_card(r, &site_map, paths["basePath"].as_str().unwrap_or("")))
        .collect();
    let recent_faqs: Vec<Value> = recent_rows
        .iter()
        .map(|r| map_faq_row_to_card(r, &site_map, paths["basePath"].as_str().unwrap_or("")))
        .collect();
    let hot_keywords: Vec<Value> = kw_rows
        .iter()
        .map(|r| {
            let kw: String = r.try_get("keyword").unwrap_or_default();
            let count = r.try_get::<i32, _>("hit_count").unwrap_or(0);
            json!({
                "keyword": kw,
                "count": count,
                "url": format!("{clean_base}/tag/{}", js_encode_uri_component(&kw)),
            })
        })
        .collect();

    let site_pills: Option<Vec<Value>> = if req_meta.mode == "global_hub" {
        let mut pills = vec![json!({"id": "all", "siteKey": "", "name": "全部站点", "url": "/faq", "active": true})];
        for s in all_sites {
            if s.status == "active" && s.faq_config.faq_enabled && s.faq_config.portal_enabled {
                let url = match (&s.primary_domain, s.faq_config.force_primary_domain) {
                    (Some(pd), true) => format!("{}://{}/", pd.protocol, pd.domain),
                    _ => format!("/faq/site/{}", js_encode_uri_component(&s.site_key)),
                };
                pills.push(json!({
                    "id": s.id,
                    "siteKey": s.site_key,
                    "name": s.name,
                    "url": url,
                    "active": false,
                }));
            }
        }
        Some(pills)
    } else {
        None
    };

    let main_entity: Vec<Value> = featured_faqs
        .iter()
        .take(10)
        .map(|f| {
            json!({
                "@type": "Question",
                "name": f["question"],
                "acceptedAnswer": {"@type": "Answer", "text": f["summary"]},
            })
        })
        .collect();
    let faq_schema = json!({
        "@context": "https://schema.org",
        "@type": "FAQPage",
        "mainEntity": main_entity,
    });
    let robots = if let Some(s) = site {
        if s.faq_config.seo_robots_index { "index,follow" } else { "noindex,nofollow" }
    } else {
        "index,follow"
    };
    let canonical_url = format!("{origin}{}", paths["home"].as_str().unwrap_or("/"));
    let seo_description = site
        .map(|s| s.faq_config.seo_description.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| site_view["portalSubtitle"].as_str().unwrap_or("").to_string());

    let mut ctx = Map::new();
    ctx.insert("pageType".into(), json!("home"));
    ctx.insert("themeKey".into(), json!(theme_key));
    ctx.insert("releaseNo".into(), json!("1"));
    ctx.insert("site".into(), site_view.clone());
    ctx.insert("paths".into(), paths.clone());
    ctx.insert("seo".into(), json!({
        "title": site_view["portalTitle"],
        "description": seo_description,
        "keywords": hot_keywords.iter().map(|k| k["keyword"].clone()).collect::<Vec<_>>(),
        "canonicalUrl": canonical_url,
        "robots": robots,
        "ogType": "website",
        "jsonLd": [faq_schema],
    }));
    ctx.insert("customCss".into(), json!(site.map(|s| s.faq_config.custom_css.clone()).unwrap_or_default()));
    if let Some(pills) = site_pills {
        ctx.insert("sitePills".into(), Value::Array(pills));
    }
    ctx.insert("nowYear".into(), json!(year_now()));
    ctx.insert("home".into(), json!({
        "totalFaqs": total_faqs,
        "totalCategories": categories.len(),
        "hotKeywords": hot_keywords,
        "categories": categories,
        "featuredFaqs": featured_faqs,
        "recentFaqs": recent_faqs,
    }));
    let ctx_val = Value::Object(ctx);
    let html = render_with_fallback(state, &theme_key, &ctx_val);
    Ok(PortalOutcome::Html {
        status: 200,
        html,
        noindex: robots.contains("noindex"),
    })
}

// ---- renderList ----

pub struct ListQuery {
    pub q: Option<String>,
    pub category: Option<String>,
    pub tag: Option<String>,
    pub sort: Option<String>,
    pub page: Option<f64>,
}

fn build_list_href(
    clean_base: &str,
    active_cat: &str,
    active_tag: &str,
    q: &str,
    sort: &str,
    overrides: (Option<i64>, Option<&str>, Option<&str>, Option<&str>, Option<&str>),
) -> String {
    let (o_page, o_sort, o_cat, o_tag, o_q) = overrides;
    let next_cat = o_cat.unwrap_or(active_cat);
    let next_tag = o_tag.unwrap_or(active_tag);
    let next_q = o_q.unwrap_or(q);
    let next_sort = o_sort.unwrap_or(sort);
    let next_page = o_page.unwrap_or(1);

    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    if !next_q.is_empty() {
        ser.append_pair("q", next_q);
    }
    if !next_cat.is_empty() && (!next_tag.is_empty() || !next_q.is_empty()) {
        ser.append_pair("category", next_cat);
    }
    if !next_tag.is_empty() && (!next_cat.is_empty() || !next_q.is_empty()) {
        ser.append_pair("tag", next_tag);
    }
    if !next_sort.is_empty() && next_sort != "hot" {
        ser.append_pair("sort", next_sort);
    }
    if next_page > 1 {
        ser.append_pair("page", &next_page.to_string());
    }
    let qs = ser.finish();

    let mut base_href = format!("{clean_base}/list");
    if !next_cat.is_empty() && next_tag.is_empty() && next_q.is_empty() {
        base_href = format!("{clean_base}/category/{}", js_encode_uri_component(next_cat));
    } else if !next_tag.is_empty() && next_cat.is_empty() && next_q.is_empty() {
        base_href = format!("{clean_base}/tag/{}", js_encode_uri_component(next_tag));
    }
    if qs.is_empty() {
        base_href
    } else {
        format!("{base_href}?{qs}")
    }
}

pub async fn render_list(
    state: &AppState,
    req_meta: &PortalRequestMeta,
    site: Option<&PortalSiteRecord>,
    platform: &FullFaqSettings,
    all_sites: &[PortalSiteRecord],
    query: &ListQuery,
    skip_access_check: bool,
) -> Result<PortalOutcome, String> {
    let tenant_id = site.map(|s| s.tenant_id.as_str()).unwrap_or(platform_tenant_id());
    let active_category = query.category.clone().unwrap_or_default().trim().to_string();
    let active_tag = query.tag.clone().unwrap_or_default().trim().to_string();
    let q = query.q.clone().unwrap_or_default().trim().to_string();
    let sort = match query.sort.as_deref() {
        Some("newest") => "newest",
        Some("helpful") => "helpful",
        _ => "hot",
    }
    .to_string();
    let sub_path = if !active_category.is_empty() {
        format!("/category/{}", js_encode_uri_component(&active_category))
    } else if !active_tag.is_empty() {
        format!("/tag/{}", js_encode_uri_component(&active_tag))
    } else {
        "/list".to_string()
    };
    if !skip_access_check {
        if let Some(blocked) = evaluate_access(state, req_meta, platform, site, &sub_path) {
            return Ok(blocked);
        }
    }
    let theme_key = site
        .map(|s| s.faq_config.theme_key.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| if platform.default_theme_key.is_empty() { "default".into() } else { platform.default_theme_key.clone() });
    let paths = build_paths(req_meta, site, &theme_key, "1");
    let site_view = build_site_view(req_meta, site);
    let origin = build_origin(req_meta, site);
    let site_map = site_map_of(all_sites);

    let site_page_size = site.map(|s| s.faq_config.page_size).unwrap_or(12);
    // Math.min(50, Math.max(6, Number(site?.faqConfig.pageSize || 12)))
    let page_size = 6f64.max(site_page_size as f64).min(50.0) as i64;

    let req_page_raw = query.page.unwrap_or(1.0);
    let req_page = if req_page_raw.is_nan() || req_page_raw == 0.0 {
        1.0
    } else {
        req_page_raw.max(1.0)
    };

    // base scope for categories/tags
    let mut base_params: Vec<SqlParam> = vec![SqlParam::S(tenant_id.to_string())];
    let mut base_where = "tenant_id = $1::uuid AND status = 'published' AND audience = 'public'".to_string();
    if let Some(s) = site {
        base_params.push(SqlParam::U(Uuid::parse_str(&s.id).map_err(|e| e.to_string())?));
        let n = base_params.len();
        let clause = if s.faq_config.include_global_faqs {
            format!("(site_id = ${n} OR site_id IS NULL)")
        } else {
            format!("site_id = ${n}")
        };
        base_where.push_str(" AND ");
        base_where.push_str(&clause);
    }

    // filtered params
    let mut filter_params: Vec<SqlParam> = vec![SqlParam::S(tenant_id.to_string())];
    let mut where_parts: Vec<String> = vec![
        "tenant_id = $1::uuid".to_string(),
        "status = 'published'".to_string(),
        "audience = 'public'".to_string(),
    ];
    if let Some(s) = site {
        filter_params.push(SqlParam::U(Uuid::parse_str(&s.id).map_err(|e| e.to_string())?));
        let n = filter_params.len();
        let clause = if s.faq_config.include_global_faqs {
            format!("(site_id = ${n} OR site_id IS NULL)")
        } else {
            format!("site_id = ${n}")
        };
        where_parts.push(clause);
    }
    if !active_category.is_empty() && active_category != "all" {
        filter_params.push(SqlParam::S(active_category.clone()));
        let n = filter_params.len();
        where_parts.push(format!("category = ${n}"));
    }
    if !active_tag.is_empty() {
        filter_params.push(SqlParam::S(active_tag.clone()));
        let n = filter_params.len();
        where_parts.push(format!("(${n} = ANY(keywords) OR question ILIKE '%' || ${n} || '%' OR summary ILIKE '%' || ${n} || '%')"));
    }
    if !q.is_empty() {
        filter_params.push(SqlParam::S(format!("%{q}%")));
        let n = filter_params.len();
        where_parts.push(format!("(question ILIKE ${n} OR summary ILIKE ${n} OR answer_md ILIKE ${n} OR array_to_string(keywords, ' ') ILIKE ${n})"));
    }

    let order_by = match sort.as_str() {
        "newest" => "updated_at DESC, question_hit_count DESC",
        "helpful" => "helpful_yes DESC, page_views DESC, updated_at DESC",
        _ => "question_hit_count DESC, page_views DESC, updated_at DESC",
    };

    let cat_sql = format!("SELECT COALESCE(NULLIF(TRIM(category), ''), '常见问题') AS category, COUNT(*)::int AS cnt FROM faq_documents WHERE {base_where} GROUP BY 1 ORDER BY cnt DESC, category ASC");
    let count_sql = format!("SELECT COUNT(*)::int AS total FROM faq_documents WHERE {}", where_parts.join(" AND "));
    let tag_sql = format!("SELECT kw, COUNT(*)::int AS cnt FROM faq_documents, unnest(keywords) AS kw WHERE {base_where} GROUP BY kw ORDER BY cnt DESC, kw ASC LIMIT 16");

    let cat_rows = bind_params(sqlx::query(&cat_sql), &base_params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let total: i64 = {
        let row = bind_params(sqlx::query(&count_sql), &filter_params)
            .fetch_one(&state.db)
            .await
            .map_err(|e| e.to_string())?;
        row.try_get::<i32, _>("total").unwrap_or(0) as i64
    };
    let tag_rows = bind_params(sqlx::query(&tag_sql), &base_params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;

    let total_pages = ((total as f64) / (page_size as f64)).ceil().max(1.0) as i64;
    let page = (req_page as i64).min(total_pages).max(1);
    let offset = (page - 1) * page_size;

    let mut page_params: Vec<SqlParam> = filter_params
        .iter()
        .map(|p| match p {
            SqlParam::S(s) => SqlParam::S(s.clone()),
            SqlParam::U(u) => SqlParam::U(*u),
            SqlParam::I(i) => SqlParam::I(*i),
        })
        .collect();
    page_params.push(SqlParam::I(page_size));
    let limit_idx = page_params.len();
    page_params.push(SqlParam::I(offset));
    let offset_idx = page_params.len();
    let items_sql = format!(
        "SELECT * FROM faq_documents WHERE {} ORDER BY {order_by} LIMIT ${limit_idx} OFFSET ${offset_idx}",
        where_parts.join(" AND ")
    );
    let items_rows = bind_params(sqlx::query(&items_sql), &page_params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;

    let clean_base = paths["basePath"].as_str().unwrap_or("").trim_end_matches('/').to_string();
    let href = |ov: (Option<i64>, Option<&str>, Option<&str>, Option<&str>, Option<&str>)| -> String {
        build_list_href(&clean_base, &active_category, &active_tag, &q, &sort, ov)
    };

    let categories: Vec<Value> = cat_rows
        .iter()
        .map(|r| {
            let name = r.try_get::<String, _>("category").unwrap_or_default();
            let cnt = r.try_get::<i32, _>("cnt").unwrap_or(0);
            json!({
                "name": name,
                "count": cnt,
                "url": format!("{clean_base}/category/{}", js_encode_uri_component(&name)),
                "active": name == active_category,
            })
        })
        .collect();
    let popular_tags: Vec<Value> = tag_rows
        .iter()
        .map(|r| {
            let kw = r.try_get::<String, _>("kw").unwrap_or_default();
            let cnt = r.try_get::<i32, _>("cnt").unwrap_or(0);
            json!({
                "keyword": kw,
                "count": cnt,
                "url": format!("{clean_base}/tag/{}", js_encode_uri_component(&kw)),
                "active": kw == active_tag,
            })
        })
        .collect();

    let start_page = (page - 2).max(1);
    let end_page = total_pages.min(start_page + 4);
    let mut pages: Vec<Value> = Vec::new();
    let mut i = start_page;
    while i <= end_page {
        pages.push(json!({
            "number": i,
            "url": href((Some(i), None, None, None, None)),
            "active": i == page,
        }));
        i += 1;
    }
    let prev_url = if page > 1 { Some(href((Some(page - 1), None, None, None, None))) } else { None };
    let next_url = if page < total_pages { Some(href((Some(page + 1), None, None, None, None))) } else { None };
    let canonical_path = href((Some(page), None, None, None, None));
    let robots = if let Some(s) = site {
        if s.faq_config.seo_robots_index { "index,follow" } else { "noindex,nofollow" }
    } else {
        "index,follow"
    };

    let title_prefix = if !active_category.is_empty() {
        format!("{active_category} · 常见问题")
    } else if !active_tag.is_empty() {
        format!("#{active_tag} · 常见问题")
    } else if !q.is_empty() {
        format!("搜索「{q}」")
    } else {
        "全部常见问题".to_string()
    };

    let portal_title = site_view["portalTitle"].as_str().unwrap_or("").to_string();
    let portal_subtitle = site_view["portalSubtitle"].as_str().unwrap_or("").to_string();
    let seo_description = site
        .map(|s| s.faq_config.seo_description.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or(portal_subtitle.clone());

    let sort_urls = json!({
        "hot": href((Some(1), Some("hot"), None, None, None)),
        "newest": href((Some(1), Some("newest"), None, None, None)),
        "helpful": href((Some(1), Some("helpful"), None, None, None)),
    });
    let items: Vec<Value> = items_rows
        .iter()
        .map(|r| map_faq_row_to_card(r, &site_map, paths["basePath"].as_str().unwrap_or("")))
        .collect();

    let seo_robots = if !q.is_empty() { "noindex,follow".to_string() } else { robots.to_string() };
    let seo = json!({
        "title": format!("{title_prefix} - {portal_title}"),
        "description": seo_description,
        "keywords": popular_tags.iter().take(8).map(|t| t["keyword"].clone()).collect::<Vec<_>>(),
        "canonicalUrl": format!("{origin}{canonical_path}"),
        "robots": seo_robots,
        "ogType": "website",
        "jsonLd": [{
            "@context": "https://schema.org",
            "@type": "BreadcrumbList",
            "itemListElement": [
                {"@type": "ListItem", "position": 1, "name": portal_title, "item": format!("{origin}{}", paths["home"].as_str().unwrap_or("/"))},
                {"@type": "ListItem", "position": 2, "name": title_prefix, "item": format!("{origin}{canonical_path}")},
            ],
        }],
        "prevUrl": prev_url.as_ref().map(|u| format!("{origin}{u}")),
        "nextUrl": next_url.as_ref().map(|u| format!("{origin}{u}")),
    });

    let mut ctx = Map::new();
    ctx.insert("pageType".into(), json!("list"));
    ctx.insert("themeKey".into(), json!(theme_key));
    ctx.insert("releaseNo".into(), json!("1"));
    ctx.insert("site".into(), site_view);
    ctx.insert("paths".into(), paths);
    ctx.insert("seo".into(), seo);
    ctx.insert("customCss".into(), json!(site.map(|s| s.faq_config.custom_css.clone()).unwrap_or_default()));
    ctx.insert("nowYear".into(), json!(year_now()));
    ctx.insert("list".into(), json!({
        "query": q,
        "activeCategory": active_category,
        "activeTag": active_tag,
        "sort": sort,
        "sortUrls": sort_urls,
        "total": total,
        "categories": categories,
        "popularTags": popular_tags,
        "items": items,
        "pagination": {
            "page": page,
            "pageSize": page_size,
            "total": total,
            "totalPages": total_pages,
            "hasPrev": page > 1,
            "hasNext": page < total_pages,
            "prevUrl": prev_url,
            "nextUrl": next_url,
            "pages": pages,
        },
    }));
    let ctx_val = Value::Object(ctx);
    let html = render_with_fallback(state, &theme_key, &ctx_val);
    Ok(PortalOutcome::Html {
        status: 200,
        html,
        noindex: !q.is_empty() || robots.contains("noindex"),
    })
}

// ---- renderDetail ----

pub struct DetailOptions {
    pub increment_views: bool,
    pub allow_non_public: bool,
    pub skip_access_check: bool,
}

pub async fn render_detail(
    state: &AppState,
    req_meta: &PortalRequestMeta,
    explicit_site: Option<&PortalSiteRecord>,
    slug: &str,
    platform: &FullFaqSettings,
    all_sites: &[PortalSiteRecord],
    options: &DetailOptions,
) -> Result<PortalOutcome, String> {
    let tenant_id = explicit_site.map(|s| s.tenant_id.as_str()).unwrap_or(platform_tenant_id());
    let sql = if options.allow_non_public {
        "SELECT * FROM faq_documents WHERE tenant_id = $1::uuid AND slug = $2 LIMIT 1"
    } else {
        "SELECT * FROM faq_documents WHERE tenant_id = $1::uuid AND slug = $2 AND status = 'published' AND audience = 'public' LIMIT 1"
    };
    let faq_row = sqlx::query(sql)
        .bind(tenant_id)
        .bind(slug)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let Some(faq) = faq_row else {
        return Ok(PortalOutcome::NotFound { message: "FAQ not found".to_string() });
    };

    let site_map = site_map_of(all_sites);
    let faq_id: Uuid = faq.try_get("id").map_err(|e| e.to_string())?;
    let faq_site_id: Option<Uuid> = faq.try_get("site_id").ok().flatten();
    let faq_owner_site = faq_site_id.and_then(|sid| site_map.get(&sid.to_string())).cloned();
    let effective_site: Option<PortalSiteRecord> = explicit_site.cloned().or(faq_owner_site.clone());

    if let Some(explicit) = explicit_site {
        if !options.allow_non_public {
            let belongs = faq_site_id.map(|u| u.to_string()).as_deref() == Some(explicit.id.as_str())
                || (explicit.faq_config.include_global_faqs && faq_site_id.is_none());
            if !belongs {
                return Ok(PortalOutcome::NotFound { message: "FAQ does not belong to this site".to_string() });
            }
        }
    }

    if !options.skip_access_check && !options.allow_non_public {
        if let Some(blocked) = evaluate_access(
            state,
            req_meta,
            platform,
            effective_site.as_ref(),
            &format!("/p/{}", js_encode_uri_component(slug)),
        ) {
            return Ok(blocked);
        }
    }

    if options.increment_views {
        let _ = sqlx::query("UPDATE faq_documents SET page_views = page_views + 1 WHERE id = $1")
            .bind(faq_id)
            .execute(&state.db)
            .await;
    }

    let theme_key = effective_site
        .as_ref()
        .map(|s| s.faq_config.theme_key.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| if platform.default_theme_key.is_empty() { "default".into() } else { platform.default_theme_key.clone() });
    let paths = build_paths(req_meta, effective_site.as_ref(), &theme_key, "1");
    let site_view = build_site_view(req_meta, effective_site.as_ref());
    let origin = build_origin(req_meta, effective_site.as_ref());
    let clean_base = paths["basePath"].as_str().unwrap_or("").trim_end_matches('/').to_string();

    let answer_md: String = faq.try_get("answer_md").unwrap_or_default();
    let (answer_html, toc) = render_safe_markdown_with_toc(&answer_md);

    // Related + ordered FAQs in same site scope
    let mut rel_params: Vec<SqlParam> = vec![
        SqlParam::S(tenant_id.to_string()),
        SqlParam::U(faq_id),
    ];
    if let Some(es) = &effective_site {
        rel_params.push(SqlParam::U(Uuid::parse_str(&es.id).map_err(|e| e.to_string())?));
    }
    let rel_site_n = 3usize;
    let rel_scope = effective_site
        .as_ref()
        .map(|es| {
            if es.faq_config.include_global_faqs {
                format!(" AND (site_id = ${rel_site_n} OR site_id IS NULL)")
            } else {
                format!(" AND site_id = ${rel_site_n}")
            }
        })
        .unwrap_or_default();
    let category: String = {
        let c: String = faq.try_get("category").unwrap_or_default();
        if c.is_empty() { "常见问题".to_string() } else { c }
    };
    rel_params.push(SqlParam::S(category.clone()));
    let category_idx = rel_params.len();
    let rel_sql = format!(
        "SELECT * FROM faq_documents WHERE tenant_id = $1::uuid AND status = 'published' AND audience = 'public' AND id != $2{rel_scope} ORDER BY (category = ${category_idx}) DESC, question_hit_count DESC, updated_at DESC LIMIT 4"
    );
    let related_rows = bind_params(sqlx::query(&rel_sql), &rel_params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;

    let mut ordered_params: Vec<SqlParam> = vec![SqlParam::S(tenant_id.to_string())];
    if let Some(es) = &effective_site {
        ordered_params.push(SqlParam::U(Uuid::parse_str(&es.id).map_err(|e| e.to_string())?));
    }
    let ordered_scope = effective_site
        .as_ref()
        .map(|es| {
            if es.faq_config.include_global_faqs {
                " AND (site_id = $2 OR site_id IS NULL)".to_string()
            } else {
                " AND site_id = $2".to_string()
            }
        })
        .unwrap_or_default();
    let ordered_sql = format!(
        "SELECT id, slug, question FROM faq_documents WHERE tenant_id = $1::uuid AND status = 'published' AND audience = 'public'{ordered_scope} ORDER BY question_hit_count DESC, updated_at DESC LIMIT 100"
    );
    let ordered_rows = bind_params(sqlx::query(&ordered_sql), &ordered_params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let idx = ordered_rows.iter().position(|r| r.try_get::<Uuid, _>("id").ok() == Some(faq_id));
    let prev_row = idx.and_then(|i| if i > 0 { Some(&ordered_rows[i - 1]) } else { None });
    let next_row = idx.and_then(|i| ordered_rows.get(i + 1));

    let category_url = format!("{clean_base}/category/{}", js_encode_uri_component(&category));
    let keywords: Vec<String> = faq.try_get::<Vec<String>, _>("keywords").unwrap_or_default();
    let updated_iso = row_iso(&faq, "updated_at");
    let updated_date = js_slice(&updated_iso, 10);
    let slug_actual: String = faq.try_get("slug").unwrap_or_default();
    let question: String = faq.try_get("question").unwrap_or_default();
    let summary: String = faq.try_get("summary").unwrap_or_default();
    let canonical_path = format!("{clean_base}/p/{}", js_encode_uri_component(&slug_actual));
    let canonical_url = format!("{origin}{canonical_path}");
    let robots = if let Some(es) = &effective_site {
        if es.faq_config.seo_robots_index { "index,follow" } else { "noindex,nofollow" }
    } else {
        "index,follow"
    };
    let portal_title = site_view["portalTitle"].as_str().unwrap_or("").to_string();
    let seo_description = if summary.is_empty() {
        js_slice(&answer_md, 155)
    } else {
        summary.clone()
    };
    let page_views_base: i32 = faq.try_get::<Option<i32>, _>("page_views").ok().flatten().unwrap_or(0);
    let page_views = page_views_base + if options.increment_views { 1 } else { 0 };
    let source_conv_count = faq
        .try_get::<Vec<Uuid>, _>("source_conversation_ids")
        .map(|v| v.len())
        .unwrap_or(0);
    let version: i32 = faq.try_get::<Option<i32>, _>("version").ok().flatten().unwrap_or(1);
    let helpful_yes: i32 = faq.try_get::<Option<i32>, _>("helpful_yes").ok().flatten().unwrap_or(0);
    let helpful_no: i32 = faq.try_get::<Option<i32>, _>("helpful_no").ok().flatten().unwrap_or(0);

    let answer_text_for_ld = if !summary.is_empty() {
        format!("{summary}\n\n{answer_md}")
    } else {
        answer_md.clone()
    };
    let related_faqs: Vec<Value> = related_rows
        .iter()
        .map(|r| map_faq_row_to_card(r, &site_map, paths["basePath"].as_str().unwrap_or("")))
        .collect();
    let prev_faq = prev_row.map(|r| {
        let s: String = r.try_get("slug").unwrap_or_default();
        json!({
            "slug": s,
            "question": r.try_get::<String, _>("question").unwrap_or_default(),
            "url": format!("{clean_base}/p/{}", js_encode_uri_component(&s)),
        })
    });
    let next_faq = next_row.map(|r| {
        let s: String = r.try_get("slug").unwrap_or_default();
        json!({
            "slug": s,
            "question": r.try_get::<String, _>("question").unwrap_or_default(),
            "url": format!("{clean_base}/p/{}", js_encode_uri_component(&s)),
        })
    });
    let site_name = faq_owner_site
        .as_ref()
        .map(|s| s.name.clone())
        .or_else(|| effective_site.as_ref().map(|s| s.name.clone()))
        .unwrap_or_else(|| "全部站点通用".to_string());

    let keywords_out: Vec<Value> = keywords
        .iter()
        .map(|k| json!({"keyword": k, "url": format!("{clean_base}/tag/{}", js_encode_uri_component(k))}))
        .collect();

    let seo = json!({
        "title": format!("{question} - {portal_title}"),
        "description": seo_description,
        "keywords": keywords,
        "canonicalUrl": canonical_url,
        "robots": robots,
        "ogType": "article",
        "jsonLd": [
            {
                "@context": "https://schema.org",
                "@type": "FAQPage",
                "mainEntity": [{
                    "@type": "Question",
                    "name": question,
                    "acceptedAnswer": {
                        "@type": "Answer",
                        "text": answer_text_for_ld,
                    },
                }],
            },
            {
                "@context": "https://schema.org",
                "@type": "BreadcrumbList",
                "itemListElement": [
                    {"@type": "ListItem", "position": 1, "name": portal_title, "item": format!("{origin}{}", paths["home"].as_str().unwrap_or("/"))},
                    {"@type": "ListItem", "position": 2, "name": category, "item": format!("{origin}{category_url}")},
                    {"@type": "ListItem", "position": 3, "name": question, "item": canonical_url},
                ],
            },
        ],
    });

    let mut ctx = Map::new();
    ctx.insert("pageType".into(), json!("detail"));
    ctx.insert("themeKey".into(), json!(theme_key));
    ctx.insert("releaseNo".into(), json!("1"));
    ctx.insert("site".into(), site_view);
    ctx.insert("paths".into(), paths);
    ctx.insert("seo".into(), seo);
    ctx.insert(
        "customCss".into(),
        json!(effective_site.as_ref().map(|s| s.faq_config.custom_css.clone()).unwrap_or_default()),
    );
    ctx.insert("nowYear".into(), json!(year_now()));
    ctx.insert("detail".into(), json!({
        "id": faq_id.to_string(),
        "slug": slug_actual,
        "question": question,
        "summary": summary,
        "answerHtml": answer_html,
        "category": category,
        "categoryUrl": category_url,
        "keywords": keywords_out,
        "siteName": site_name,
        "version": version,
        "pageViews": page_views,
        "sourceConversationCount": source_conv_count,
        "helpfulYes": helpful_yes,
        "helpfulNo": helpful_no,
        "updatedAt": updated_iso,
        "updatedDate": updated_date,
        "toc": toc,
        "relatedFaqs": related_faqs,
        "prevFaq": prev_faq,
        "nextFaq": next_faq,
    }));
    let ctx_val = Value::Object(ctx);
    let html = render_with_fallback(state, &theme_key, &ctx_val);
    Ok(PortalOutcome::Html {
        status: 200,
        html,
        noindex: robots.contains("noindex"),
    })
}

// ---- sitemap / robots / llms ----

pub async fn render_sitemap_xml(
    state: &AppState,
    req_meta: &PortalRequestMeta,
    site: Option<&PortalSiteRecord>,
    platform: &FullFaqSettings,
) -> Result<(u16, String), String> {
    let tenant_id = site.map(|s| s.tenant_id.as_str()).unwrap_or(platform_tenant_id());
    if !platform.module_enabled || !platform.public_portal_enabled {
        return Ok((404, String::new()));
    }
    if site.is_none() && !platform.global_hub_enabled {
        return Ok((404, String::new()));
    }
    if let Some(s) = site {
        if s.status == "paused"
            || !s.faq_config.faq_enabled
            || !s.faq_config.portal_enabled
            || !s.faq_config.seo_robots_index
        {
            return Ok((404, String::new()));
        }
    }
    let mut params: Vec<SqlParam> = vec![SqlParam::S(tenant_id.to_string())];
    let mut plen = params.len();
    let scope = faq_scope_clause(site, &mut plen, true);
    if site.is_some() {
        params.push(SqlParam::U(Uuid::parse_str(&site.unwrap().id).map_err(|e| e.to_string())?));
    }
    let sql = format!(
        "SELECT slug, category, updated_at FROM faq_documents WHERE tenant_id = $1::uuid AND status = 'published' AND audience = 'public'{scope} ORDER BY updated_at DESC"
    );
    let rows = bind_params(sqlx::query(&sql), &params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let origin = build_origin(req_meta, site).trim_end_matches('/').to_string();
    let base_path = if req_meta.mode == "custom_domain" {
        String::new()
    } else if let Some(s) = site {
        format!("/faq/site/{}", js_encode_uri_component(&s.site_key))
    } else {
        "/faq".to_string()
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut categories: Vec<String> = Vec::new();
    for r in &rows {
        let c: String = r.try_get("category").unwrap_or_default();
        let c = if c.is_empty() { "常见问题".to_string() } else { c };
        if seen.insert(c.clone()) {
            categories.push(c);
        }
    }
    let mut urls: Vec<String> = Vec::new();
    let home_path = if base_path.is_empty() { "/".to_string() } else { base_path.clone() };
    urls.push(format!(
        "<url><loc>{}</loc><changefreq>daily</changefreq><priority>1.0</priority></url>",
        escape_html(&format!("{origin}{home_path}"))
    ));
    urls.push(format!(
        "<url><loc>{}</loc><changefreq>daily</changefreq><priority>0.9</priority></url>",
        escape_html(&format!("{origin}{base_path}/list"))
    ));
    for cat in &categories {
        urls.push(format!(
            "<url><loc>{}</loc><changefreq>weekly</changefreq><priority>0.8</priority></url>",
            escape_html(&format!("{origin}{base_path}/category/{}", js_encode_uri_component(cat)))
        ));
    }
    for r in &rows {
        let slug: String = r.try_get("slug").unwrap_or_default();
        // Node: new Date(String(row.updated_at)).toISOString() loses sub-second precision
        let dt: Option<DateTime<Utc>> = r.try_get("updated_at").ok().flatten();
        let updated = dt
            .map(|d| d.format("%Y-%m-%dT%H:%M:%S.000Z").to_string())
            .unwrap_or_else(|| Utc::now().format("%Y-%m-%dT%H:%M:%S.000Z").to_string());
        urls.push(format!(
            "<url><loc>{}</loc><lastmod>{}</lastmod><changefreq>weekly</changefreq><priority>0.8</priority></url>",
            escape_html(&format!("{origin}{base_path}/p/{}", js_encode_uri_component(&slug))),
            updated
        ));
    }
    Ok((
        200,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n{}\n</urlset>",
            urls.join("\n")
        ),
    ))
}

pub fn render_robots_txt(
    req_meta: &PortalRequestMeta,
    site: Option<&PortalSiteRecord>,
    platform: &FullFaqSettings,
) -> String {
    let allowed = platform.module_enabled
        && platform.public_portal_enabled
        && match site {
            None => true,
            Some(s) => {
                s.status == "active"
                    && s.faq_config.faq_enabled
                    && s.faq_config.portal_enabled
                    && s.faq_config.seo_robots_index
            }
        };
    if !allowed {
        return "User-agent: *\nDisallow: /\n".to_string();
    }
    let origin = build_origin(req_meta, site).trim_end_matches('/').to_string();
    format!("User-agent: *\nAllow: /\nSitemap: {origin}/sitemap.xml\n")
}

pub async fn render_llms_txt(
    state: &AppState,
    req_meta: &PortalRequestMeta,
    site: Option<&PortalSiteRecord>,
    platform: &FullFaqSettings,
) -> Result<(u16, String), String> {
    let tenant_id = site.map(|s| s.tenant_id.as_str()).unwrap_or(platform_tenant_id());
    let blocked = !platform.module_enabled
        || !platform.public_portal_enabled
        || match site {
            Some(s) => s.status == "paused" || !s.faq_config.faq_enabled || !s.faq_config.portal_enabled,
            None => false,
        };
    if blocked {
        return Ok((404, String::new()));
    }
    let mut params: Vec<SqlParam> = vec![SqlParam::S(tenant_id.to_string())];
    let mut plen = params.len();
    let scope = faq_scope_clause(site, &mut plen, true);
    if site.is_some() {
        params.push(SqlParam::U(Uuid::parse_str(&site.unwrap().id).map_err(|e| e.to_string())?));
    }
    let sql = format!(
        "SELECT slug, question, summary, category FROM faq_documents WHERE tenant_id = $1::uuid AND status = 'published' AND audience = 'public'{scope} ORDER BY question_hit_count DESC, updated_at DESC LIMIT 100"
    );
    let rows = bind_params(sqlx::query(&sql), &params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let origin = build_origin(req_meta, site).trim_end_matches('/').to_string();
    let base_path = if req_meta.mode == "custom_domain" {
        String::new()
    } else if let Some(s) = site {
        format!("/faq/site/{}", js_encode_uri_component(&s.site_key))
    } else {
        "/faq".to_string()
    };
    let title = site
        .map(|s| s.faq_config.portal_title.clone())
        .unwrap_or_else(|| "客服系统 · 帮助中心".to_string());
    let subtitle = site
        .map(|s| s.faq_config.portal_subtitle.clone())
        .unwrap_or_else(|| "官方 FAQ 帮助中心索引".to_string());
    let mut lines: Vec<String> = vec![
        format!("# {title}"),
        String::new(),
        format!("> {subtitle}"),
        String::new(),
        "## FAQ 目录".to_string(),
        String::new(),
    ];
    for r in &rows {
        let slug: String = r.try_get("slug").unwrap_or_default();
        let question: String = r.try_get("question").unwrap_or_default();
        let summary: String = r.try_get("summary").unwrap_or_default();
        let category: String = r.try_get("category").unwrap_or_default();
        let category = if category.is_empty() { "常见问题".to_string() } else { category };
        let cleaned_summary = summary
            .split(|c| c == '\n')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!(
            "- [{question}]({origin}{base_path}/p/{}) ({category}): {}",
            js_encode_uri_component(&slug),
            js_slice(&cleaned_summary, 160)
        ));
    }
    lines.push(String::new());
    Ok((200, lines.join("\n")))
}

// Keep unused imports referenced
#[allow(dead_code)]
fn _keep(x: &str) -> String {
    sanitize_hex_color(x, "#0F62FE");
    String::new()
}
