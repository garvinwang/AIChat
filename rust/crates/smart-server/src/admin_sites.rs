//! Port of apps/api/src/modules/sites.controller.ts and DemoSiteService
//! (apps/api/src/modules/demo-site.service.ts).

use crate::audit::{self, AuditActor};
use crate::auth::{client_ip, require_auth, Actor};
use crate::chat_page_config::{normalize_platform_chat_settings, normalize_site_chat_page_config};
use crate::error::ApiError;
use crate::faq_markdown::render_safe_markdown_with_toc;
use crate::faq_portal_config::{
    is_valid_theme_key, normalize_platform_faq_settings, normalize_site_faq_config,
    strip_port_from_host, FullFaqSettings, SiteFaqConfig, SiteFaqDomainInfo,
};
use crate::marketing_defaults::{
    build_default_marketing_config, normalize_marketing_config, MarketingConfig,
};
use crate::site_origin::{normalize_allowed_domain_entry, normalize_allowed_domains_list};
use crate::state::AppState;
use crate::tenant::platform_tenant_id;
use crate::util::{
    iso_utc, js_encode_uri_component, js_len, js_num_value, js_or, js_slice, js_truthy,
};
use crate::validation::{type_name, ZodErrors};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use fancy_regex::Regex;
use rand::RngCore;
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use uuid::Uuid;

const BIZ_TZ: &str = "Asia/Shanghai";

const DEMO_SITE_ID: &str = "22222222-2222-4222-8222-222222222299";
const DEMO_SITE_KEY: &str = "sk_demo_zhiyun_01";

const DEMO_KB_PRICING: &str = "77777777-7777-4777-8777-777777777791";
const DEMO_KB_EMBED: &str = "77777777-7777-4777-8777-777777777792";
const DEMO_KB_REFUND: &str = "77777777-7777-4777-8777-777777777793";
const DEMO_PROC_SALES: &str = "88888888-8888-4888-8888-888888888891";
const DEMO_PROC_REFUND: &str = "88888888-8888-4888-8888-888888888892";
const DEMO_CONN_HEALTH: &str = "99999999-9999-4999-8999-999999999991";
const DEMO_VISITOR_1: &str = "33333333-3333-4333-8333-333333333391";
const DEMO_VISITOR_2: &str = "33333333-3333-4333-8333-333333333392";
const DEMO_VISITOR_3: &str = "33333333-3333-4333-8333-333333333393";
const DEMO_VISITOR_4: &str = "33333333-3333-4333-8333-333333333394";
const DEMO_VISITOR_5: &str = "33333333-3333-4333-8333-333333333395";
const DEMO_CONV_1: &str = "44444444-4444-4444-8444-444444444491";
const DEMO_CONV_2: &str = "44444444-4444-4444-8444-444444444492";
const DEMO_CONV_3: &str = "44444444-4444-4444-8444-444444444493";
const DEMO_CONV_4: &str = "44444444-4444-4444-8444-444444444494";
const DEMO_CONV_5: &str = "44444444-4444-4444-8444-444444444495";
const DEMO_CAND_1: &str = "55555555-5555-4555-8555-555555555591";
const DEMO_CAND_2: &str = "55555555-5555-4555-8555-555555555592";

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn flatten_error(errs: ZodErrors) -> ApiError {
    ApiError::Raw {
        status: StatusCode::BAD_REQUEST,
        body: errs.flatten(),
    }
}

fn internal_err(e: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(e.to_string())
}

fn is_uuid_like(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
            .expect("regex")
    });
    re.is_match(s).unwrap_or(false)
}

// ---- zod-compatible validation helpers ----

fn validate_string_value(
    v: &Value,
    min: Option<usize>,
    max: Option<usize>,
) -> Result<String, String> {
    let Value::String(raw) = v else {
        return Err(format!("Expected string, received {}", type_name(v)));
    };
    let len = js_len(raw);
    if let Some(n) = min {
        if len < n {
            return Err(format!("String must contain at least {n} character(s)"));
        }
    }
    if let Some(n) = max {
        if len > n {
            return Err(format!("String must contain at most {n} character(s)"));
        }
    }
    Ok(raw.clone())
}

fn add_opt_string(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    min: Option<usize>,
    max: Option<usize>,
    errs: &mut ZodErrors,
) -> Option<String> {
    let v = obj.get(key)?;
    match validate_string_value(v, min, max) {
        Ok(s) => Some(s),
        Err(e) => {
            errs.add_field(err_field, e);
            None
        }
    }
}

fn add_req_string(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    min: Option<usize>,
    max: Option<usize>,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(key) {
        None => {
            errs.add_field(err_field, "Required");
            None
        }
        Some(v) => match validate_string_value(v, min, max) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(err_field, e);
                None
            }
        },
    }
}

fn add_default_string(
    obj: &Map<String, Value>,
    key: &str,
    default: &str,
    err_field: &str,
    errs: &mut ZodErrors,
) -> String {
    match obj.get(key) {
        None => default.to_string(),
        Some(v) => match validate_string_value(v, None, None) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field(err_field, e);
                default.to_string()
            }
        },
    }
}

fn add_opt_bool(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    errs: &mut ZodErrors,
) -> Option<bool> {
    let v = obj.get(key)?;
    match v {
        Value::Bool(b) => Some(*b),
        other => {
            errs.add_field(err_field, format!("Expected boolean, received {}", type_name(other)));
            None
        }
    }
}

fn add_opt_enum(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    allowed: &[&str],
    errs: &mut ZodErrors,
) -> Option<String> {
    let v = obj.get(key)?;
    let expected = allowed
        .iter()
        .map(|x| format!("'{x}'"))
        .collect::<Vec<_>>()
        .join(" | ");
    let Value::String(s) = v else {
        errs.add_field(
            err_field,
            format!("Expected {expected}, received {}", type_name(v)),
        );
        return None;
    };
    if allowed.contains(&s.as_str()) {
        Some(s.clone())
    } else {
        errs.add_field(
            err_field,
            format!("Invalid enum value. Expected {expected}, received '{s}'"),
        );
        None
    }
}

fn add_default_enum(
    obj: &Map<String, Value>,
    key: &str,
    default: &str,
    err_field: &str,
    allowed: &[&str],
    errs: &mut ZodErrors,
) -> String {
    match obj.get(key) {
        None => default.to_string(),
        Some(_) => add_opt_enum(obj, key, err_field, allowed, errs)
            .unwrap_or_else(|| default.to_string()),
    }
}

fn add_opt_int_range(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    min: i64,
    max: i64,
    errs: &mut ZodErrors,
) -> Option<i64> {
    let v = obj.get(key)?;
    match v {
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            let mut ok = true;
            if !f.is_finite() || f.fract() != 0.0 {
                errs.add_field(err_field, "Expected integer, received float");
                ok = false;
            }
            if f < min as f64 {
                errs.add_field(
                    err_field,
                    format!("Number must be greater than or equal to {min}"),
                );
                ok = false;
            }
            if f > max as f64 {
                errs.add_field(
                    err_field,
                    format!("Number must be less than or equal to {max}"),
                );
                ok = false;
            }
            if ok {
                Some(f as i64)
            } else {
                None
            }
        }
        other => {
            errs.add_field(err_field, format!("Expected number, received {}", type_name(other)));
            None
        }
    }
}

fn add_opt_literal_301_302(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    errs: &mut ZodErrors,
) -> Option<i64> {
    let v = obj.get(key)?;
    match v {
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f == 301.0 {
                Some(301)
            } else if f == 302.0 {
                Some(302)
            } else {
                errs.add_field(err_field, "Invalid input");
                None
            }
        }
        _ => {
            errs.add_field(err_field, "Invalid input");
            None
        }
    }
}

fn add_opt_record(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    errs: &mut ZodErrors,
) -> Option<Map<String, Value>> {
    let v = obj.get(key)?;
    match v {
        Value::Object(m) => Some(m.clone()),
        other => {
            errs.add_field(err_field, format!("Expected object, received {}", type_name(other)));
            None
        }
    }
}

fn add_opt_record_array(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    errs: &mut ZodErrors,
) -> Option<Vec<Value>> {
    let v = obj.get(key)?;
    let Value::Array(items) = v else {
        errs.add_field(err_field, format!("Expected array, received {}", type_name(v)));
        return None;
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::Object(m) => out.push(Value::Object(m.clone())),
            other => errs.add_field(
                err_field,
                format!("Expected object, received {}", type_name(other)),
            ),
        }
    }
    Some(out)
}

fn add_opt_string_array(
    obj: &Map<String, Value>,
    key: &str,
    err_field: &str,
    arr_max: Option<usize>,
    item_min: Option<usize>,
    item_max: Option<usize>,
    errs: &mut ZodErrors,
) -> Option<Vec<String>> {
    let v = obj.get(key)?;
    let Value::Array(items) = v else {
        errs.add_field(err_field, format!("Expected array, received {}", type_name(v)));
        return None;
    };
    if let Some(m) = arr_max {
        if items.len() > m {
            errs.add_field(
                err_field,
                format!("Array must contain at most {m} element(s)"),
            );
        }
    }
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::String(s) => {
                let len = js_len(s);
                let mut ok = true;
                if let Some(n) = item_min {
                    if len < n {
                        errs.add_field(
                            err_field,
                            format!("String must contain at least {n} character(s)"),
                        );
                        ok = false;
                    }
                }
                if let Some(n) = item_max {
                    if len > n {
                        errs.add_field(
                            err_field,
                            format!("String must contain at most {n} character(s)"),
                        );
                        ok = false;
                    }
                }
                if ok {
                    out.push(s.clone());
                } else {
                    out.push(s.clone());
                }
            }
            other => errs.add_field(
                err_field,
                format!("Expected string, received {}", type_name(other)),
            ),
        }
    }
    Some(out)
}

fn merge_nested_errors(parent: &str, sub: &ZodErrors, errs: &mut ZodErrors) {
    for m in &sub.form {
        errs.add_field(parent, m.clone());
    }
    for (_, msgs) in &sub.fields {
        for m in msgs {
            errs.add_field(parent, m.clone());
        }
    }
}

// ---- request schemas ----

struct CreateSiteInput {
    name: String,
    domain: String,
    theme_color: String,
    kb_scope: String,
    brand_title: Option<String>,
    welcome: Option<String>,
    chat_mode: String,
}

fn parse_create_site(v: &Value) -> Result<CreateSiteInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Value::Object(obj) = v else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let name = add_req_string(obj, "name", "name", Some(1), Some(100), &mut errs);
    let domain = add_req_string(obj, "domain", "domain", Some(1), Some(200), &mut errs);
    let theme_color = add_default_string(obj, "themeColor", "#0F62FE", "themeColor", &mut errs);
    let kb_scope = add_default_string(
        obj,
        "kbScope",
        "公开产品与报价库",
        "kbScope",
        &mut errs,
    );
    let brand_title = add_opt_string(obj, "brandTitle", "brandTitle", None, None, &mut errs);
    let welcome = add_opt_string(obj, "welcome", "welcome", None, None, &mut errs);
    let chat_mode = add_default_enum(
        obj,
        "chatMode",
        "hybrid",
        "chatMode",
        &["service", "marketing", "hybrid"],
        &mut errs,
    );
    if !errs.ok() {
        return Err(errs);
    }
    Ok(CreateSiteInput {
        name: name.unwrap_or_default(),
        domain: domain.unwrap_or_default(),
        theme_color,
        kb_scope,
        brand_title,
        welcome,
        chat_mode,
    })
}

struct PlatformChatPatch {
    public_base_url: Option<String>,
    cname_target: Option<String>,
    default_footer_text: Option<String>,
}

fn parse_platform_chat_patch(v: &Value) -> Result<PlatformChatPatch, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Value::Object(obj) = v else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let public_base_url = add_opt_string(
        obj,
        "publicBaseUrl",
        "publicBaseUrl",
        None,
        Some(500),
        &mut errs,
    );
    let cname_target = add_opt_string(
        obj,
        "cnameTarget",
        "cnameTarget",
        None,
        Some(255),
        &mut errs,
    );
    let default_footer_text = add_opt_string(
        obj,
        "defaultFooterText",
        "defaultFooterText",
        None,
        Some(120),
        &mut errs,
    );
    if !errs.ok() {
        return Err(errs);
    }
    Ok(PlatformChatPatch {
        public_base_url,
        cname_target,
        default_footer_text,
    })
}

fn parse_header_links(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<Vec<Value>> {
    let v = obj.get("headerLinks")?;
    let Value::Array(items) = v else {
        errs.add_field(field, format!("Expected array, received {}", type_name(v)));
        return None;
    };
    if items.len() > 6 {
        errs.add_field(field, "Array must contain at most 6 element(s)");
    }
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::Object(m) => {
                let mut rec = Map::new();
                if let Some(label) = add_req_string(m, "label", field, Some(1), Some(40), errs) {
                    rec.insert("label".into(), json!(label));
                }
                if let Some(url) = add_req_string(m, "url", field, Some(1), Some(500), errs) {
                    rec.insert("url".into(), json!(url));
                }
                if let Some(ext) = add_opt_bool(m, "external", field, errs) {
                    rec.insert("external".into(), json!(ext));
                }
                out.push(Value::Object(rec));
            }
            other => errs.add_field(
                field,
                format!("Expected object, received {}", type_name(other)),
            ),
        }
    }
    Some(out)
}

fn parse_sidebar_slides(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<Vec<Value>> {
    let v = obj.get("sidebarSlides")?;
    let Value::Array(items) = v else {
        errs.add_field(field, format!("Expected array, received {}", type_name(v)));
        return None;
    };
    if items.len() > 5 {
        errs.add_field(field, "Array must contain at most 5 element(s)");
    }
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::Object(m) => {
                let mut rec = Map::new();
                if let Some(id) = add_opt_string(m, "id", field, None, Some(40), errs) {
                    rec.insert("id".into(), json!(id));
                }
                if let Some(image_url) =
                    add_req_string(m, "imageUrl", field, Some(1), Some(600), errs)
                {
                    rec.insert("imageUrl".into(), json!(image_url));
                }
                if let Some(caption) = add_opt_string(m, "caption", field, None, Some(120), errs) {
                    rec.insert("caption".into(), json!(caption));
                }
                if let Some(link_url) =
                    add_opt_string(m, "linkUrl", field, None, Some(800), errs)
                {
                    rec.insert("linkUrl".into(), json!(link_url));
                }
                out.push(Value::Object(rec));
            }
            other => errs.add_field(
                field,
                format!("Expected object, received {}", type_name(other)),
            ),
        }
    }
    Some(out)
}

fn parse_faq_config_patch_obj(obj: &Map<String, Value>, errs: &mut ZodErrors) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(v) = add_opt_bool(obj, "faqEnabled", "faqEnabled", errs) {
        out.insert("faqEnabled".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "portalEnabled", "portalEnabled", errs) {
        out.insert("portalEnabled".into(), json!(v));
    }
    if let Some(v) = add_opt_enum(
        obj,
        "disabledAction",
        "disabledAction",
        &["not_found", "redirect", "maintenance"],
        errs,
    ) {
        out.insert("disabledAction".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "redirectUrl", "redirectUrl", None, Some(1000), errs) {
        out.insert("redirectUrl".into(), json!(v));
    }
    if let Some(v) = add_opt_literal_301_302(obj, "redirectStatus", "redirectStatus", errs) {
        out.insert("redirectStatus".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(
        obj,
        "preservePathOnRedirect",
        "preservePathOnRedirect",
        errs,
    ) {
        out.insert("preservePathOnRedirect".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(
        obj,
        "allowDefaultPathAccess",
        "allowDefaultPathAccess",
        errs,
    ) {
        out.insert("allowDefaultPathAccess".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "forcePrimaryDomain", "forcePrimaryDomain", errs) {
        out.insert("forcePrimaryDomain".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "includeGlobalFaqs", "includeGlobalFaqs", errs) {
        out.insert("includeGlobalFaqs".into(), json!(v));
    }
    if let Some(v) = add_opt_int_range(obj, "pageSize", "pageSize", 6, 50, errs) {
        out.insert("pageSize".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "portalTitle", "portalTitle", None, Some(100), errs) {
        out.insert("portalTitle".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "portalSubtitle", "portalSubtitle", None, Some(260), errs)
    {
        out.insert("portalSubtitle".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "logoUrl", "logoUrl", None, Some(500), errs) {
        out.insert("logoUrl".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "faviconUrl", "faviconUrl", None, Some(500), errs) {
        out.insert("faviconUrl".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "homeUrl", "homeUrl", None, Some(500), errs) {
        out.insert("homeUrl".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "footerText", "footerText", None, Some(240), errs) {
        out.insert("footerText".into(), json!(v));
    }
    if let Some(v) = parse_header_links(obj, "headerLinks", errs) {
        out.insert("headerLinks".into(), Value::Array(v));
    }
    if let Some(v) = add_opt_string(obj, "seoDescription", "seoDescription", None, Some(260), errs)
    {
        out.insert("seoDescription".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "seoRobotsIndex", "seoRobotsIndex", errs) {
        out.insert("seoRobotsIndex".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "embedWidget", "embedWidget", errs) {
        out.insert("embedWidget".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "themeKey", "themeKey", Some(1), Some(48), errs) {
        out.insert("themeKey".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "customCss", "customCss", None, Some(20000), errs) {
        out.insert("customCss".into(), json!(v));
    }
    out
}

fn parse_chat_page_config_patch_obj(
    obj: &Map<String, Value>,
    errs: &mut ZodErrors,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(v) = add_opt_bool(obj, "enabled", "enabled", errs) {
        out.insert("enabled".into(), json!(v));
    }
    if let Some(v) = add_opt_enum(
        obj,
        "launchMode",
        "launchMode",
        &["embedded", "standalone_redirect", "responsive_hybrid"],
        errs,
    ) {
        out.insert("launchMode".into(), json!(v));
    }
    if let Some(v) = add_opt_enum(
        obj,
        "openTarget",
        "openTarget",
        &["new_tab", "popup_window", "same_tab"],
        errs,
    ) {
        out.insert("openTarget".into(), json!(v));
    }
    if let Some(v) = add_opt_enum(
        obj,
        "mobileLaunchMode",
        "mobileLaunchMode",
        &["embedded", "same_tab", "new_tab"],
        errs,
    ) {
        out.insert("mobileLaunchMode".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(
        obj,
        "showPopoutButtonInWidget",
        "showPopoutButtonInWidget",
        errs,
    ) {
        out.insert("showPopoutButtonInWidget".into(), json!(v));
    }
    if let Some(v) = add_opt_enum(
        obj,
        "domainMode",
        "domainMode",
        &["platform", "custom_domain", "custom_url"],
        errs,
    ) {
        out.insert("domainMode".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "customUrl", "customUrl", None, Some(800), errs) {
        out.insert("customUrl".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(
        obj,
        "allowPlatformPathAccess",
        "allowPlatformPathAccess",
        errs,
    ) {
        out.insert("allowPlatformPathAccess".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "forcePrimaryDomain", "forcePrimaryDomain", errs) {
        out.insert("forcePrimaryDomain".into(), json!(v));
    }
    if let Some(v) = add_opt_enum(
        obj,
        "layoutMode",
        "layoutMode",
        &["centered_card", "fullscreen"],
        errs,
    ) {
        out.insert("layoutMode".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "pageTitle", "pageTitle", None, Some(100), errs) {
        out.insert("pageTitle".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "headerTitle", "headerTitle", None, Some(100), errs) {
        out.insert("headerTitle".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "headerColor", "headerColor", None, Some(20), errs) {
        out.insert("headerColor".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "logoUrl", "logoUrl", None, Some(600), errs) {
        out.insert("logoUrl".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "hotlinePhone", "hotlinePhone", None, Some(40), errs) {
        out.insert("hotlinePhone".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "soundEnabledDefault", "soundEnabledDefault", errs) {
        out.insert("soundEnabledDefault".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "showPoweredBy", "showPoweredBy", errs) {
        out.insert("showPoweredBy".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "poweredByText", "poweredByText", None, Some(120), errs) {
        out.insert("poweredByText".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "showNoticeBanner", "showNoticeBanner", errs) {
        out.insert("showNoticeBanner".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "noticeText", "noticeText", None, Some(600), errs) {
        out.insert("noticeText".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "showStatusTip", "showStatusTip", errs) {
        out.insert("showStatusTip".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "statusTipText", "statusTipText", None, Some(200), errs) {
        out.insert("statusTipText".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "openingMessage", "openingMessage", None, Some(1000), errs)
    {
        out.insert("openingMessage".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "showQuickPromptsBar", "showQuickPromptsBar", errs) {
        out.insert("showQuickPromptsBar".into(), json!(v));
    }
    if let Some(v) = add_opt_string_array(obj, "quickPrompts", "quickPrompts", Some(6), None, Some(60), errs)
    {
        out.insert(
            "quickPrompts".into(),
            Value::Array(v.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(v) = add_opt_bool(obj, "showInlinePhoneBar", "showInlinePhoneBar", errs) {
        out.insert("showInlinePhoneBar".into(), json!(v));
    }
    if let Some(v) = add_opt_string(
        obj,
        "inlinePhonePlaceholder",
        "inlinePhonePlaceholder",
        None,
        Some(32),
        errs,
    ) {
        out.insert("inlinePhonePlaceholder".into(), json!(v));
    }
    if let Some(v) = add_opt_string(
        obj,
        "inlinePhoneButtonText",
        "inlinePhoneButtonText",
        None,
        Some(16),
        errs,
    ) {
        out.insert("inlinePhoneButtonText".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "showSidebar", "showSidebar", errs) {
        out.insert("showSidebar".into(), json!(v));
    }
    if let Some(v) = parse_sidebar_slides(obj, "sidebarSlides", errs) {
        out.insert("sidebarSlides".into(), Value::Array(v));
    }
    if let Some(v) = add_opt_string(obj, "companyIntro", "companyIntro", None, Some(600), errs) {
        out.insert("companyIntro".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "wechatQrUrl", "wechatQrUrl", None, Some(600), errs) {
        out.insert("wechatQrUrl".into(), json!(v));
    }
    if let Some(v) = add_opt_string(obj, "wechatQrCaption", "wechatQrCaption", None, Some(60), errs)
    {
        out.insert("wechatQrCaption".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "showSidebarHotline", "showSidebarHotline", errs) {
        out.insert("showSidebarHotline".into(), json!(v));
    }
    if let Some(v) = add_opt_bool(obj, "showSidebarFaqs", "showSidebarFaqs", errs) {
        out.insert("showSidebarFaqs".into(), json!(v));
    }
    out
}

struct UpdateSiteInput {
    name: Option<String>,
    is_demo: Option<bool>,
    allowed_domains: Option<Vec<String>>,
    status: Option<String>,
    theme_json: Option<Map<String, Value>>,
    proactive_rules_json: Option<Vec<Value>>,
    chat_mode: Option<String>,
    marketing_config_json: Option<Map<String, Value>>,
    faq_config_json: Option<Map<String, Value>>,
    chat_page_config_json: Option<Map<String, Value>>,
    prompt_id: Option<Option<String>>,
}

fn parse_update_site(v: &Value) -> Result<UpdateSiteInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Value::Object(obj) = v else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let name = add_opt_string(obj, "name", "name", Some(1), Some(100), &mut errs);
    let allowed_domains = add_opt_string_array(
        obj,
        "allowedDomains",
        "allowedDomains",
        None,
        Some(1),
        None,
        &mut errs,
    );
    let status = add_opt_enum(obj, "status", "status", &["active", "paused"], &mut errs);
    let is_demo = add_opt_bool(obj, "isDemo", "isDemo", &mut errs);
    let theme_json = add_opt_record(obj, "themeJson", "themeJson", &mut errs);
    let proactive_rules_json = add_opt_record_array(
        obj,
        "proactiveRulesJson",
        "proactiveRulesJson",
        &mut errs,
    );
    let chat_mode = add_opt_enum(
        obj,
        "chatMode",
        "chatMode",
        &["service", "marketing", "hybrid"],
        &mut errs,
    );
    let marketing_config_json = add_opt_record(
        obj,
        "marketingConfigJson",
        "marketingConfigJson",
        &mut errs,
    );

    let mut faq_config_json = None;
    if let Some(val) = obj.get("faqConfigJson") {
        match val {
            Value::Object(m) => {
                let mut sub = ZodErrors::default();
                let parsed = parse_faq_config_patch_obj(m, &mut sub);
                merge_nested_errors("faqConfigJson", &sub, &mut errs);
                faq_config_json = Some(parsed);
            }
            other => {
                errs.add_field(
                    "faqConfigJson",
                    format!("Expected object, received {}", type_name(other)),
                );
            }
        }
    }

    let mut chat_page_config_json = None;
    if let Some(val) = obj.get("chatPageConfigJson") {
        match val {
            Value::Object(m) => {
                let mut sub = ZodErrors::default();
                let parsed = parse_chat_page_config_patch_obj(m, &mut sub);
                merge_nested_errors("chatPageConfigJson", &sub, &mut errs);
                chat_page_config_json = Some(parsed);
            }
            other => {
                errs.add_field(
                    "chatPageConfigJson",
                    format!("Expected object, received {}", type_name(other)),
                );
            }
        }
    }

    let prompt_id = match obj.get("promptId") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => {
            if is_uuid_like(s) {
                Some(Some(s.clone()))
            } else {
                errs.add_field("promptId", "Invalid uuid");
                None
            }
        }
        Some(other) => {
            errs.add_field(
                "promptId",
                format!("Expected string, received {}", type_name(other)),
            );
            None
        }
    };

    if !errs.ok() {
        return Err(errs);
    }
    Ok(UpdateSiteInput {
        name,
        is_demo,
        allowed_domains,
        status,
        theme_json,
        proactive_rules_json,
        chat_mode,
        marketing_config_json,
        faq_config_json,
        chat_page_config_json,
        prompt_id,
    })
}

struct AddFaqDomainInput {
    domain: String,
    is_primary: Option<bool>,
    protocol: String,
    dns_record_type: String,
}

fn parse_add_faq_domain(v: &Value) -> Result<AddFaqDomainInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Value::Object(obj) = v else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let domain = add_req_string(obj, "domain", "domain", Some(3), Some(255), &mut errs);
    let is_primary = add_opt_bool(obj, "isPrimary", "isPrimary", &mut errs);
    let protocol = add_default_enum(
        obj,
        "protocol",
        "https",
        "protocol",
        &["http", "https"],
        &mut errs,
    );
    let dns_record_type = add_default_enum(
        obj,
        "dnsRecordType",
        "CNAME",
        "dnsRecordType",
        &["CNAME", "A"],
        &mut errs,
    );
    if !errs.ok() {
        return Err(errs);
    }
    Ok(AddFaqDomainInput {
        domain: domain.unwrap_or_default(),
        is_primary,
        protocol,
        dns_record_type,
    })
}

// ---- URL / domain validation helpers ----

fn url_host_port(u: &url::Url) -> String {
    let raw_host = u.host_str().unwrap_or("");
    let host = if raw_host.contains(':') && !raw_host.starts_with('[') {
        format!("[{raw_host}]")
    } else {
        raw_host.to_string()
    };
    match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    }
}

fn validate_public_base_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        ApiError::BadRequest(format!(
            "Agent 客服域名格式无效，必须以 http:// 或 https:// 开头（例如 https://chat.yourcompany.com）：{trimmed}"
        ))
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(ApiError::BadRequest(
            "Agent 客服域名仅允许 http:// 或 https:// 协议".into(),
        ));
    }
    let pathname = parsed.path().trim_end_matches('/');
    Ok(format!(
        "{}://{}{}",
        parsed.scheme(),
        url_host_port(&parsed),
        pathname
    ))
}

fn validate_redirect_url(raw: &str, forbidden_hosts: &[String]) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        ApiError::BadRequest(format!(
            "跳转目标 URL 格式无效，必须以 http:// 或 https:// 开头：{trimmed}"
        ))
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(ApiError::BadRequest(
            "跳转目标仅允许 http:// 或 https:// 协议".into(),
        ));
    }
    let target_host = parsed.host_str().unwrap_or("").to_lowercase();
    let forbidden: HashSet<String> = forbidden_hosts
        .iter()
        .map(|h| strip_port_from_host(h))
        .filter(|h| !h.is_empty())
        .collect();
    if forbidden.contains(&target_host) {
        return Err(ApiError::BadRequest(format!(
            "跳转目标域名 ({target_host}) 不能指向本站已绑定的 FAQ 域名，否则会触发重定向死循环"
        )));
    }
    Ok(parsed.to_string())
}

fn validate_chat_custom_url(raw: &str, forbidden_hosts: &[String]) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        ApiError::BadRequest(format!(
            "外部跳转 URL 格式无效，必须以 http:// 或 https:// 开头：{trimmed}"
        ))
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(ApiError::BadRequest(
            "外部跳转 URL 仅允许 http:// 或 https:// 协议".into(),
        ));
    }
    let target_host = parsed.host_str().unwrap_or("").to_lowercase();
    let forbidden: HashSet<String> = forbidden_hosts
        .iter()
        .map(|h| strip_port_from_host(h))
        .filter(|h| !h.is_empty())
        .collect();
    if forbidden.contains(&target_host) {
        return Err(ApiError::BadRequest(format!(
            "外部跳转目标 ({target_host}) 不能指向本站已绑定的独立客服域名，否则可能产生重定向循环"
        )));
    }
    Ok(js_slice(&parsed.to_string(), 800))
}

fn get_console_host_set() -> HashSet<String> {
    let mut set: HashSet<String> = ["localhost", "127.0.0.1", "::1"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Ok(raw) = std::env::var("CONSOLE_HOSTS") {
        let re = Regex::new(r"[,;\s]+").expect("regex");
        for part in re.split(&raw).flatten() {
            let h = strip_port_from_host(part);
            if !h.is_empty() {
                set.insert(h);
            }
        }
    }
    for var in ["PUBLIC_WEB_URL", "PUBLIC_API_URL"] {
        if let Ok(url_var) = std::env::var(var) {
            if url_var.is_empty() {
                continue;
            }
            if let Ok(parsed) = url::Url::parse(&url_var) {
                if let Some(host) = parsed.host_str() {
                    if !host.is_empty() {
                        set.insert(host.to_lowercase());
                    }
                }
            }
        }
    }
    set
}

fn normalize_and_validate_custom_domain(raw: &str) -> Result<String, ApiError> {
    let mut cleaned = raw.trim().to_lowercase();
    if cleaned.starts_with("http://") {
        cleaned = cleaned[7..].to_string();
    } else if cleaned.starts_with("https://") {
        cleaned = cleaned[8..].to_string();
    }
    if let Some(i) = cleaned.find(|c| c == '/' || c == '?' || c == '#') {
        cleaned = cleaned[..i].to_string();
    }
    let cleaned = strip_port_from_host(&cleaned);
    if cleaned.is_empty() {
        return Err(ApiError::BadRequest(
            "请输入有效的自定义域名，例如 help.example.com".into(),
        ));
    }
    if cleaned.contains('*') {
        return Err(ApiError::BadRequest(
            "不支持泛域名通配符，请填写具体的子域名或主域名（如 help.example.com）".into(),
        ));
    }
    static IPV4_RE: OnceLock<Regex> = OnceLock::new();
    let ipv4 = IPV4_RE.get_or_init(|| Regex::new(r"^\d{1,3}(?:\.\d{1,3}){3}$").expect("regex"));
    if ipv4.is_match(&cleaned).unwrap_or(false) || cleaned.contains(':') {
        return Err(ApiError::BadRequest(
            "请绑定标准域名，不支持直接绑定 IP 地址".into(),
        ));
    }
    static DOMAIN_RE: OnceLock<Regex> = OnceLock::new();
    let domain_re = DOMAIN_RE.get_or_init(|| {
        Regex::new(r"^(?=.{4,253}$)(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$")
            .expect("regex")
    });
    if !domain_re.is_match(&cleaned).unwrap_or(false) {
        return Err(ApiError::BadRequest(format!(
            "域名格式无效（需为标准小写域名，如 help.brand.com）：{cleaned}"
        )));
    }
    if get_console_host_set().contains(&cleaned) {
        return Err(ApiError::BadRequest(format!(
            "不能将系统管理台域名（{cleaned}）绑定为站点独立 FAQ 域名"
        )));
    }
    Ok(cleaned)
}

// ---- config JSON formatting ----

fn site_faq_config_to_json(c: &SiteFaqConfig) -> Value {
    let links: Vec<Value> = c
        .header_links
        .iter()
        .map(|h| json!({ "label": h.label, "url": h.url, "external": h.external }))
        .collect();
    json!({
        "faqEnabled": c.faq_enabled,
        "portalEnabled": c.portal_enabled,
        "disabledAction": c.disabled_action,
        "redirectUrl": c.redirect_url,
        "redirectStatus": c.redirect_status,
        "preservePathOnRedirect": c.preserve_path_on_redirect,
        "allowDefaultPathAccess": c.allow_default_path_access,
        "forcePrimaryDomain": c.force_primary_domain,
        "includeGlobalFaqs": c.include_global_faqs,
        "pageSize": c.page_size,
        "portalTitle": c.portal_title,
        "portalSubtitle": c.portal_subtitle,
        "logoUrl": c.logo_url,
        "faviconUrl": c.favicon_url,
        "homeUrl": c.home_url,
        "footerText": c.footer_text,
        "headerLinks": links,
        "seoDescription": c.seo_description,
        "seoRobotsIndex": c.seo_robots_index,
        "embedWidget": c.embed_widget,
        "themeKey": c.theme_key,
        "customCss": c.custom_css,
    })
}

fn domain_info_to_json(d: &SiteFaqDomainInfo) -> Value {
    json!({
        "id": d.id,
        "siteId": d.site_id,
        "domain": d.domain,
        "isPrimary": d.is_primary,
        "protocol": d.protocol,
        "verificationStatus": d.verification_status,
        "dnsRecordType": d.dns_record_type,
        "resolvedTargets": d.resolved_targets,
        "lastCheckedAt": d.last_checked_at,
        "lastError": d.last_error,
        "createdAt": d.created_at,
        "updatedAt": d.updated_at,
    })
}

fn row_opt_string(r: &PgRow, col: &str) -> Option<String> {
    r.try_get::<Option<String>, _>(col).ok().flatten()
}

fn row_opt_uuid_string(r: &PgRow, col: &str) -> Option<String> {
    match r.try_get::<Option<Uuid>, _>(col) {
        Ok(v) => v.map(|u| u.to_string()),
        Err(_) => row_opt_string(r, col),
    }
}

fn row_opt_json(r: &PgRow, col: &str) -> Option<Value> {
    r.try_get::<Option<Value>, _>(col).ok().flatten()
}

fn row_bool(r: &PgRow, col: &str) -> bool {
    r.try_get::<Option<bool>, _>(col)
        .ok()
        .flatten()
        .unwrap_or(false)
}

fn row_i64(r: &PgRow, col: &str) -> i64 {
    if let Ok(v) = r.try_get::<Option<i64>, _>(col) {
        return v.unwrap_or(0);
    }
    if let Ok(v) = r.try_get::<Option<i32>, _>(col) {
        return v.map(|x| x as i64).unwrap_or(0);
    }
    0
}

fn row_datetime(r: &PgRow, col: &str) -> Option<DateTime<Utc>> {
    r.try_get::<Option<DateTime<Utc>>, _>(col).ok().flatten()
}

fn format_domain_row(r: &PgRow) -> SiteFaqDomainInfo {
    let protocol = if row_opt_string(r, "protocol").as_deref() == Some("http") {
        "http"
    } else {
        "https"
    };
    let verification_status = match row_opt_string(r, "verification_status").as_deref() {
        Some("verified") => "verified",
        Some("failed") => "failed",
        _ => "pending",
    };
    let dns_record_type = if row_opt_string(r, "dns_record_type").as_deref() == Some("A") {
        "A"
    } else {
        "CNAME"
    };
    let last_error = row_opt_string(r, "last_error").filter(|s| !s.is_empty());
    let now_iso = iso_utc(Utc::now());
    SiteFaqDomainInfo {
        id: row_opt_uuid_string(r, "id").unwrap_or_default(),
        site_id: row_opt_uuid_string(r, "site_id").unwrap_or_default(),
        domain: row_opt_string(r, "domain").unwrap_or_default(),
        is_primary: row_bool(r, "is_primary"),
        protocol: protocol.to_string(),
        verification_status: verification_status.to_string(),
        dns_record_type: dns_record_type.to_string(),
        resolved_targets: r
            .try_get::<Option<Vec<String>>, _>("resolved_targets")
            .ok()
            .flatten()
            .unwrap_or_default(),
        last_checked_at: row_datetime(r, "last_checked_at").map(iso_utc),
        last_error,
        created_at: row_datetime(r, "created_at").map(iso_utc).unwrap_or_else(|| now_iso.clone()),
        updated_at: row_datetime(r, "updated_at").map(iso_utc).unwrap_or(now_iso),
    }
}

#[derive(Default, Clone)]
struct AssetCounts {
    knowledge: i64,
    knowledge_exclusive: i64,
    faqs: i64,
    faqs_exclusive: i64,
    faqs_published: i64,
    keywords: i64,
    keywords_exclusive: i64,
    conversations: i64,
    conversations_today: i64,
    ai_rate: Option<f64>,
    pending_handoff: i64,
    leads: i64,
    leads_new: i64,
    visitors: i64,
    procedures: i64,
    procedures_exclusive: i64,
    connectors: i64,
    connectors_exclusive: i64,
}

impl AssetCounts {
    fn to_json(&self) -> Value {
        json!({
            "knowledge": self.knowledge,
            "knowledgeExclusive": self.knowledge_exclusive,
            "faqs": self.faqs,
            "faqsExclusive": self.faqs_exclusive,
            "faqsPublished": self.faqs_published,
            "keywords": self.keywords,
            "keywordsExclusive": self.keywords_exclusive,
            "conversations": self.conversations,
            "conversationsToday": self.conversations_today,
            "aiRate": match self.ai_rate {
                Some(v) => js_num_value(v),
                None => Value::Null,
            },
            "pendingHandoff": self.pending_handoff,
            "leads": self.leads,
            "leadsNew": self.leads_new,
            "visitors": self.visitors,
            "procedures": self.procedures,
            "proceduresExclusive": self.procedures_exclusive,
            "connectors": self.connectors,
            "connectorsExclusive": self.connectors_exclusive,
        })
    }
}

struct InstallationTelemetry {
    status: String,
    last_seen_at: Option<String>,
    last_origin: Option<String>,
    last_page_url: Option<String>,
    sdk_version: Option<String>,
    boot_count: i64,
}

impl InstallationTelemetry {
    fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "lastSeenAt": self.last_seen_at,
            "lastOrigin": self.last_origin,
            "lastPageUrl": self.last_page_url,
            "sdkVersion": self.sdk_version,
            "bootCount": self.boot_count,
        })
    }
}

fn build_installation_telemetry(row: &PgRow) -> InstallationTelemetry {
    let last_seen_at = row_datetime(row, "widget_last_seen_at").map(iso_utc);
    let last_origin = row_opt_string(row, "widget_last_origin").filter(|s| !s.is_empty());
    let last_page_url = row_opt_string(row, "widget_last_page_url").filter(|s| !s.is_empty());
    let sdk_version = row_opt_string(row, "widget_sdk_version").filter(|s| !s.is_empty());
    let boot_count = row_i64(row, "widget_boot_count");
    let mut status = "not_installed";
    if last_seen_at.is_some() {
        static SITES_RE: OnceLock<Regex> = OnceLock::new();
        let re = SITES_RE.get_or_init(|| Regex::new(r"/sites(?:[/?#]|$)").expect("regex"));
        let page_match = last_page_url
            .as_deref()
            .map(|p| {
                p.contains("/widget/preview.html")
                    || p.contains("/chat/")
                    || re.is_match(p).unwrap_or(false)
            })
            .unwrap_or(false);
        let local_origin = match last_origin.as_deref() {
            None => true,
            Some(o) => {
                let lower = o.to_lowercase();
                lower.contains("127.0.0.1") || lower.contains("localhost")
            }
        };
        let is_preview_or_local_console = page_match && local_origin;
        status = if is_preview_or_local_console {
            "preview_only"
        } else {
            "connected"
        };
    }
    InstallationTelemetry {
        status: status.to_string(),
        last_seen_at,
        last_origin,
        last_page_url,
        sdk_version,
        boot_count,
    }
}

struct PromptMeta {
    bound_name: Option<String>,
    effective_name: Option<String>,
    effective_source: String,
}

fn normalize_chat_mode_str(raw: Option<&str>) -> &'static str {
    match raw {
        Some("service") => "service",
        Some("marketing") => "marketing",
        Some("hybrid") => "hybrid",
        _ => "hybrid",
    }
}

fn resolve_standalone_chat_url(
    site_key: &str,
    config: &Value,
    platform: &Value,
    primary_chat_domain: Option<&SiteFaqDomainInfo>,
) -> String {
    let domain_mode = config
        .get("domainMode")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if domain_mode == "custom_url" {
        if let Some(u) = config
            .get("customUrl")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            return u.to_string();
        }
    }
    if domain_mode == "custom_domain" {
        if let Some(d) = primary_chat_domain {
            return format!("{}://{}/", d.protocol, d.domain);
        }
    }
    let base = platform
        .get("publicBaseUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    format!("{base}/chat/{}", js_encode_uri_component(site_key))
}

fn primary_domain_json(d: Option<&SiteFaqDomainInfo>) -> Value {
    match d {
        Some(d) => json!({
            "id": d.id,
            "domain": d.domain,
            "protocol": d.protocol,
            "verificationStatus": d.verification_status,
            "url": format!("{}://{}", d.protocol, d.domain),
        }),
        None => Value::Null,
    }
}

fn pick_primary_domain(domains: &[SiteFaqDomainInfo]) -> Option<&SiteFaqDomainInfo> {
    domains
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| domains.first())
}

fn format_site_row(
    row: &PgRow,
    asset_counts: Option<&AssetCounts>,
    faq_domains: &[SiteFaqDomainInfo],
    default_theme_key: &str,
    prompt_meta: Option<&PromptMeta>,
    chat_domains: &[SiteFaqDomainInfo],
    platform_chat: Option<&Value>,
) -> Value {
    let empty_map = Map::new();
    let theme_json = row_opt_json(row, "theme_json").unwrap_or_else(|| json!({}));
    let theme = theme_json.as_object().unwrap_or(&empty_map);
    let name = row_opt_string(row, "name").unwrap_or_default();
    let clean_name = if name.is_empty() {
        "站点".to_string()
    } else {
        name.clone()
    };
    let domains: Vec<String> = row
        .try_get::<Option<Vec<String>>, _>("allowed_domains")
        .ok()
        .flatten()
        .unwrap_or_default();
    let is_demo = row_bool(row, "is_demo") || js_truthy(theme.get("isDemo"));
    let chat_mode_raw = row_opt_string(row, "chat_mode");
    let chat_mode = normalize_chat_mode_str(chat_mode_raw.as_deref());
    let marketing_json = row_opt_json(row, "marketing_config_json");
    let marketing_config = normalize_marketing_config(marketing_json.as_ref(), &clean_name, chat_mode);
    let faq_json = row_opt_json(row, "faq_config_json");
    let faq_config_struct = normalize_site_faq_config(
        faq_json.as_ref(),
        &clean_name,
        domains.first().map(|s| s.as_str()).unwrap_or(""),
        default_theme_key,
    );
    let chat_json = row_opt_json(row, "chat_page_config_json");
    let welcome_str = theme
        .get("welcome")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let chat_page_config = normalize_site_chat_page_config(
        chat_json.as_ref(),
        &clean_name,
        chat_mode,
        &marketing_config,
        welcome_str,
    );
    let primary_faq_domain = pick_primary_domain(faq_domains);
    let primary_chat_domain = pick_primary_domain(chat_domains);
    let default_platform;
    let eff_platform: &Value = match platform_chat {
        Some(v) => v,
        None => {
            default_platform = normalize_platform_chat_settings(None);
            &default_platform
        }
    };
    let site_key = row_opt_string(row, "site_key").unwrap_or_default();
    let standalone_chat_url = resolve_standalone_chat_url(
        &site_key,
        &chat_page_config,
        eff_platform,
        primary_chat_domain,
    );

    let short_name = js_or(theme.get("shortName"), &js_slice(&name, 4));
    let theme_color = js_or(theme.get("themeColor"), "#0F62FE");
    let position = js_or(theme.get("position"), "right");
    let brand_title = js_or(theme.get("brandTitle"), &format!("{name} AI 助手"));
    let welcome = js_or(
        theme.get("welcome"),
        "您好，我是您的专属 AI 客服顾问，请问有什么可以帮您？",
    );
    let quick_prompts = match theme.get("quickPrompts") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([]),
    };
    let spa_tracking = !matches!(theme.get("spaTracking"), Some(Value::Bool(false)));
    let hmac_enabled = js_truthy(theme.get("hmacEnabled"));
    let kb_scope = js_or(theme.get("kbScope"), "公开产品与报价库");
    let host_style = js_or(theme.get("hostStyle"), "corp");
    let routes = match theme.get("routes") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([{ "path": "/", "title": name }]),
    };
    let proactive_rules = match row_opt_json(row, "proactive_rules_json") {
        Some(Value::Array(a)) => Value::Array(a),
        _ => json!([]),
    };
    let installation = build_installation_telemetry(row);
    let default_counts = AssetCounts::default();
    let counts = asset_counts.unwrap_or(&default_counts);

    let prompt_id = row_opt_uuid_string(row, "prompt_id").map(Value::String);
    let prompt_name = prompt_meta
        .and_then(|p| p.bound_name.clone())
        .filter(|s| !s.is_empty())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let effective_name = prompt_meta
        .and_then(|p| p.effective_name.clone())
        .filter(|s| !s.is_empty())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let effective_source = prompt_meta
        .map(|p| p.effective_source.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "tenant_default".to_string());

    let faq_domains_json: Vec<Value> = faq_domains.iter().map(domain_info_to_json).collect();
    let chat_domains_json: Vec<Value> = chat_domains.iter().map(domain_info_to_json).collect();

    json!({
        "id": row_opt_uuid_string(row, "id"),
        "siteKey": site_key,
        "name": name,
        "shortName": short_name,
        "isDemo": is_demo,
        "domain": domains.first().cloned().unwrap_or_default(),
        "allowedDomains": domains,
        "hmacSecret": row_opt_string(row, "hmac_secret_enc"),
        "status": row_opt_string(row, "status"),
        "chatMode": chat_mode,
        "promptId": prompt_id.unwrap_or(Value::Null),
        "promptName": prompt_name,
        "effectivePromptName": effective_name,
        "effectivePromptSource": effective_source,
        "marketingConfig": serde_json::to_value(&marketing_config).unwrap_or(Value::Null),
        "faqConfig": site_faq_config_to_json(&faq_config_struct),
        "faqDomains": faq_domains_json,
        "primaryFaqDomain": primary_domain_json(primary_faq_domain),
        "chatPageConfig": chat_page_config,
        "chatDomains": chat_domains_json,
        "primaryChatDomain": primary_domain_json(primary_chat_domain),
        "standaloneChatUrl": standalone_chat_url,
        "themeColor": theme_color,
        "position": position,
        "brandTitle": brand_title,
        "welcome": welcome,
        "quickPrompts": quick_prompts,
        "spaTracking": spa_tracking,
        "hmacEnabled": hmac_enabled,
        "kbScope": kb_scope,
        "hostStyle": host_style,
        "routes": routes,
        "proactiveRules": proactive_rules,
        "installation": installation.to_json(),
        "assetCounts": counts.to_json(),
        "updatedAt": row_datetime(row, "updated_at").map(iso_utc),
    })
}

async fn get_platform_settings(state: &AppState) -> Result<FullFaqSettings, ApiError> {
    let val: Option<Value> =
        sqlx::query_scalar("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
            .bind(platform_tenant_id())
            .fetch_optional(&state.db)
            .await
            .map_err(internal_err)?;
    Ok(normalize_platform_faq_settings(val.as_ref()))
}

async fn get_platform_chat_settings(state: &AppState) -> Result<Value, ApiError> {
    let val: Option<Value> =
        sqlx::query_scalar("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
            .bind(platform_tenant_id())
            .fetch_optional(&state.db)
            .await
            .map_err(internal_err)?;
    Ok(normalize_platform_chat_settings(val.as_ref()))
}

async fn load_site_domains(
    state: &AppState,
    tenant_id: &str,
    site_id: &str,
) -> Result<Vec<SiteFaqDomainInfo>, ApiError> {
    let rows = sqlx::query(
        "SELECT * FROM site_faq_domains
         WHERE tenant_id = $1::uuid AND site_id = $2::uuid
         ORDER BY is_primary DESC, created_at ASC",
    )
    .bind(tenant_id)
    .bind(site_id)
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    Ok(rows.iter().map(format_domain_row).collect())
}

async fn load_site_chat_domains(
    state: &AppState,
    tenant_id: &str,
    site_id: &str,
) -> Result<Vec<SiteFaqDomainInfo>, ApiError> {
    let rows = sqlx::query(
        "SELECT * FROM site_chat_domains
         WHERE tenant_id = $1::uuid AND site_id = $2::uuid
         ORDER BY is_primary DESC, created_at ASC",
    )
    .bind(tenant_id)
    .bind(site_id)
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    Ok(rows.iter().map(format_domain_row).collect())
}

async fn invalidate_domains_cache(state: &AppState, domains: &[String]) {
    if domains.is_empty() {
        return;
    }
    let Some(mut conn) = state.redis.clone() else {
        return;
    };
    for d in domains {
        let key = format!("faq:domain:{}", d.to_lowercase());
        let _: Result<i64, _> = redis::cmd("DEL").arg(key).query_async(&mut conn).await;
    }
}

async fn invalidate_chat_domains_cache(state: &AppState, domains: &[String]) {
    if domains.is_empty() {
        return;
    }
    let Some(mut conn) = state.redis.clone() else {
        return;
    };
    for d in domains {
        let key = format!("chat:domain:{}", d.to_lowercase());
        let _: Result<i64, _> = redis::cmd("DEL").arg(key).query_async(&mut conn).await;
    }
}

// ---- validate/merge config helpers ----

fn merge_value_maps(base: Map<String, Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = base;
    for (k, v) in patch {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

fn validate_and_merge_faq_config(
    existing_raw: Option<&Value>,
    patch: &Map<String, Value>,
    site_name: &str,
    primary_site_domain: &str,
    bound_domains: &[SiteFaqDomainInfo],
    default_theme_key: &str,
) -> Result<SiteFaqConfig, ApiError> {
    if let Some(Value::String(raw_theme)) = patch.get("themeKey") {
        let lower = raw_theme.trim().to_lowercase();
        if !is_valid_theme_key(&lower) {
            return Err(ApiError::BadRequest(format!(
                "主题标识格式无效（仅支持小写字母、数字与短横线，长度 1-48）：{raw_theme}"
            )));
        }
    }
    let base = normalize_site_faq_config(
        existing_raw,
        site_name,
        primary_site_domain,
        default_theme_key,
    );
    let base_json = site_faq_config_to_json(&base);
    let merged = merge_value_maps(
        base_json.as_object().cloned().unwrap_or_default(),
        patch,
    );
    let mut normalized = normalize_site_faq_config(
        Some(&Value::Object(merged)),
        site_name,
        primary_site_domain,
        default_theme_key,
    );
    if let Some(Value::String(raw_theme)) = patch.get("themeKey") {
        let lower = raw_theme.trim().to_lowercase();
        normalized.theme_key = lower;
        // normalizeSiteFaqConfig already applied merge; keep explicit value for clarity.
    }
    if !normalized.redirect_url.is_empty() {
        let forbidden: Vec<String> = bound_domains.iter().map(|d| d.domain.clone()).collect();
        normalized.redirect_url = validate_redirect_url(&normalized.redirect_url, &forbidden)?;
    }
    if normalized.disabled_action == "redirect" && normalized.redirect_url.is_empty() {
        return Err(ApiError::BadRequest(
            "当关闭行为设为「跳转外部域名」时，必须填写合法的跳转目标 URL".into(),
        ));
    }
    Ok(normalized)
}

fn validate_and_merge_chat_page_config(
    existing_raw: Option<&Value>,
    patch: &Map<String, Value>,
    site_name: &str,
    chat_mode: &str,
    marketing: &MarketingConfig,
    welcome: &str,
    bound_chat_domains: &[SiteFaqDomainInfo],
) -> Result<Value, ApiError> {
    let base = normalize_site_chat_page_config(
        existing_raw,
        site_name,
        chat_mode,
        marketing,
        welcome,
    );
    let merged = merge_value_maps(
        base.as_object().cloned().unwrap_or_default(),
        patch,
    );
    let mut normalized = normalize_site_chat_page_config(
        Some(&Value::Object(merged)),
        site_name,
        chat_mode,
        marketing,
        welcome,
    );
    let custom_url = normalized
        .get("customUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !custom_url.is_empty() {
        let forbidden: Vec<String> = bound_chat_domains.iter().map(|d| d.domain.clone()).collect();
        let validated = validate_chat_custom_url(&custom_url, &forbidden)?;
        if let Some(obj) = normalized.as_object_mut() {
            obj.insert("customUrl".into(), Value::String(validated));
        }
    }
    let domain_mode = normalized
        .get("domainMode")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let final_custom_url = normalized
        .get("customUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if domain_mode == "custom_url" && final_custom_url.is_empty() {
        return Err(ApiError::BadRequest(
            "当独立页域名模式为「自定义外部 URL」时，必须填写合法的跳转地址".into(),
        ));
    }
    Ok(normalized)
}

fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

// ---- DNS resolution helpers ----

async fn resolve4(domain: &str) -> Result<Vec<String>, String> {
    match tokio::net::lookup_host((domain, 53u16)).await {
        Ok(addrs) => {
            let mut ips = Vec::new();
            for addr in addrs {
                if let std::net::IpAddr::V4(v4) = addr.ip() {
                    ips.push(v4.to_string());
                }
            }
            if ips.is_empty() {
                Err(format!("queryA ENODATA {domain}"))
            } else {
                Ok(ips)
            }
        }
        Err(_) => Err(format!("queryA ENOTFOUND {domain}")),
    }
}

fn read_resolv_nameservers() -> Vec<String> {
    let content = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let mut servers = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("nameserver") {
            let ip = rest.split_whitespace().next().unwrap_or("");
            if !ip.is_empty() {
                servers.push(ip.to_string());
            }
        }
    }
    if servers.is_empty() {
        servers.push("8.8.8.8".to_string());
    }
    servers
}

fn dns_encode_name(domain: &str, out: &mut Vec<u8>) -> Result<(), ()> {
    let trimmed = domain.trim_end_matches('.');
    if trimmed.is_empty() {
        return Err(());
    }
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(());
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Ok(())
}

fn dns_decode_name(buf: &[u8], start: usize) -> Result<(String, usize), ()> {
    let mut labels: Vec<String> = Vec::new();
    let mut offset = start;
    let mut end_offset = start;
    let mut jumped = false;
    let mut jumps = 0usize;
    loop {
        if offset >= buf.len() || jumps > 128 {
            return Err(());
        }
        let len = buf[offset] as usize;
        if len == 0 {
            if !jumped {
                end_offset = offset + 1;
            }
            break;
        }
        if len & 0xC0 == 0xC0 {
            if offset + 1 >= buf.len() {
                return Err(());
            }
            let ptr = ((len & 0x3F) << 8) | (buf[offset + 1] as usize);
            if !jumped {
                end_offset = offset + 2;
                jumped = true;
            }
            offset = ptr;
            jumps += 1;
            continue;
        }
        if len & 0xC0 != 0 || offset + 1 + len > buf.len() {
            return Err(());
        }
        let part = String::from_utf8_lossy(&buf[offset + 1..offset + 1 + len]).to_string();
        labels.push(part);
        offset += 1 + len;
        if !jumped {
            end_offset = offset;
        }
    }
    Ok((labels.join("."), end_offset))
}

fn parse_dns_cname_response(
    buf: &[u8],
    expected_id: u16,
    domain: &str,
) -> Result<Vec<String>, String> {
    if buf.len() < 12 {
        return Err(format!("queryCname ETIMEOUT {domain}"));
    }
    let id = u16::from_be_bytes([buf[0], buf[1]]);
    if id != expected_id {
        return Err(format!("queryCname ETIMEOUT {domain}"));
    }
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    let rcode = flags & 0x000F;
    if rcode != 0 {
        let code = match rcode {
            2 => "SERVFAIL",
            3 => "NXDOMAIN",
            5 => "REFUSED",
            _ => "SERVFAIL",
        };
        return Err(format!("queryCname {code} {domain}"));
    }
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut offset = 12usize;
    for _ in 0..qdcount {
        let (_, next) = dns_decode_name(buf, offset).map_err(|_| format!("queryCname ENODATA {domain}"))?;
        offset = next + 4;
        if offset > buf.len() {
            return Err(format!("queryCname ENODATA {domain}"));
        }
    }
    let mut names = Vec::new();
    for _ in 0..ancount {
        let (_, next) =
            dns_decode_name(buf, offset).map_err(|_| format!("queryCname ENODATA {domain}"))?;
        offset = next;
        if offset + 10 > buf.len() {
            return Err(format!("queryCname ENODATA {domain}"));
        }
        let rtype = u16::from_be_bytes([buf[offset], buf[offset + 1]]);
        offset += 8; // type(2)+class(2)+ttl(4)
        let rdlength = u16::from_be_bytes([buf[offset], buf[offset + 1]]) as usize;
        offset += 2;
        if offset + rdlength > buf.len() {
            return Err(format!("queryCname ENODATA {domain}"));
        }
        if rtype == 5 {
            if let Ok((cname, _)) = dns_decode_name(buf, offset) {
                names.push(cname);
            }
        }
        offset += rdlength;
    }
    if names.is_empty() {
        Err(format!("queryCname ENODATA {domain}"))
    } else {
        Ok(names)
    }
}

async fn resolve_cname(domain: &str) -> Result<Vec<String>, String> {
    let mut query = Vec::with_capacity(64);
    let id = (rand::thread_rng().next_u32() & 0xFFFF) as u16;
    query.extend_from_slice(&id.to_be_bytes());
    query.extend_from_slice(&0x0100u16.to_be_bytes());
    query.extend_from_slice(&1u16.to_be_bytes());
    query.extend_from_slice(&0u16.to_be_bytes());
    query.extend_from_slice(&0u16.to_be_bytes());
    query.extend_from_slice(&0u16.to_be_bytes());
    if dns_encode_name(domain, &mut query).is_err() {
        return Err(format!("queryCname EBADNAME {domain}"));
    }
    query.extend_from_slice(&5u16.to_be_bytes());
    query.extend_from_slice(&1u16.to_be_bytes());

    let mut last_err = format!("queryCname ETIMEOUT {domain}");
    for server in read_resolv_nameservers() {
        let addr = if server.contains(':') && !server.starts_with('[') {
            format!("[{server}]:53")
        } else {
            format!("{server}:53")
        };
        let bind_addr = if addr.starts_with('[') {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let Ok(sock) = tokio::net::UdpSocket::bind(bind_addr).await else {
            continue;
        };
        if sock.send_to(&query, &addr).await.is_err() {
            continue;
        }
        let mut buf = [0u8; 2048];
        match tokio::time::timeout(Duration::from_secs(5), sock.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) => match parse_dns_cname_response(&buf[..n], id, domain) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    last_err = e;
                    if last_err.contains("NXDOMAIN") || last_err.contains("ENODATA") {
                        return Err(last_err);
                    }
                }
            },
            _ => {
                last_err = format!("queryCname ETIMEOUT {domain}");
            }
        }
    }
    Err(last_err)
}

fn resolve_widget_release_info() -> Value {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let repo_root = if cwd.join("docker-compose.yml").exists() {
        cwd.clone()
    } else if cwd.join("../..").join("docker-compose.yml").exists() {
        cwd.parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or(cwd.clone())
    } else {
        cwd.clone()
    };
    let rel_dir = match std::env::var("RELEASES_DIR") {
        Ok(raw) if !raw.is_empty() => {
            let p = PathBuf::from(&raw);
            if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            }
        }
        _ => repo_root.join("data").join("releases"),
    };
    let cur_dir = rel_dir.join("widget").join("current");
    let sdk_path = cur_dir.join("smart.js");
    if !sdk_path.exists() {
        return json!({ "exists": false, "releaseNo": Value::Null, "bytes": 0 });
    }
    let bytes = std::fs::metadata(&sdk_path).map(|m| m.len()).unwrap_or(0);
    let mut release_no: Option<String> = None;
    let meta_path = cur_dir.join("release-meta.json");
    if meta_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<Value>(&content) {
                if let Some(rn) = meta.get("releaseNo").and_then(|v| v.as_str()) {
                    if !rn.is_empty() {
                        release_no = Some(rn.to_string());
                    }
                }
            }
        }
    }
    json!({
        "exists": true,
        "releaseNo": release_no,
        "bytes": bytes,
    })
}

// ---- platform chat settings handlers ----

/// GET /api/v1/sites/platform-chat-settings
pub async fn get_platform_chat_config(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let settings = get_platform_chat_settings(&state).await?;
    Ok(Json(json!({ "settings": settings })))
}

/// PATCH /api/v1/sites/platform-chat-settings
pub async fn update_platform_chat_config(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    let value = parse_json_body(&body)?;
    let parsed = match parse_platform_chat_patch(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };

    let cur: Option<Value> =
        sqlx::query_scalar("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
            .bind(actor.tenant_id.as_str())
            .fetch_optional(&state.db)
            .await
            .map_err(internal_err)?;
    let mut root = match cur {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let prev = normalize_platform_chat_settings(Some(&Value::Object(root.clone())));
    let prev_public = prev
        .get("publicBaseUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let prev_cname = prev
        .get("cnameTarget")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let prev_footer = prev
        .get("defaultFooterText")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let next_public_base_url = match parsed.public_base_url {
        Some(raw) => validate_public_base_url(&raw)?,
        None => prev_public,
    };
    let next_cname_target = match parsed.cname_target {
        Some(raw) => {
            let trimmed = raw.trim().to_lowercase();
            let no_proto = if trimmed.starts_with("http://") {
                trimmed[7..].to_string()
            } else if trimmed.starts_with("https://") {
                trimmed[8..].to_string()
            } else {
                trimmed
            };
            no_proto.split('/').next().unwrap_or("").to_string()
        }
        None => prev_cname,
    };
    let next_footer = match parsed.default_footer_text {
        Some(raw) => js_slice(raw.trim(), 120),
        None => prev_footer,
    };
    let footer_value = if next_footer.is_empty() {
        "客服提供智能咨询支持".to_string()
    } else {
        next_footer
    };
    root.insert(
        "chatDomain".into(),
        json!({
            "publicBaseUrl": next_public_base_url,
            "cnameTarget": next_cname_target,
            "defaultFooterText": footer_value,
        }),
    );
    let next_policy = Value::Object(root);
    sqlx::query("UPDATE tenants SET model_policy_json = $1::jsonb WHERE id = $2::uuid")
        .bind(next_policy.to_string())
        .bind(actor.tenant_id.as_str())
        .execute(&state.db)
        .await
        .map_err(internal_err)?;

    let settings = normalize_platform_chat_settings(Some(&next_policy));
    let public_for_summary = settings
        .get("publicBaseUrl")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("默认跟随系统域名");
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "platform.chat_settings.update",
        "tenant",
        Some(actor.tenant_id.as_str()),
        &format!("更新平台 Agent 客服独立域名设置 ({public_for_summary})"),
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "settings": settings })))
}

// ---- list sites ----

struct PromptInfo {
    id: String,
    name: String,
    site_ids: Option<Vec<String>>,
    is_default: bool,
    enabled: bool,
}

fn count_array_scoped(rows: &[Option<Vec<Uuid>>], site_id: &str) -> (i64, i64) {
    let mut exclusive = 0i64;
    let mut effective = 0i64;
    for r in rows {
        match r {
            Some(v) if !v.is_empty() => {
                if v.iter().any(|u| u.to_string() == site_id) {
                    exclusive += 1;
                    effective += 1;
                }
            }
            _ => {
                effective += 1;
            }
        }
    }
    (exclusive, effective)
}

fn count_nullable_scoped(
    rows: &[(Option<Uuid>, Option<String>)],
    site_id: &str,
) -> (i64, i64, i64) {
    let mut exclusive = 0i64;
    let mut effective = 0i64;
    let mut published = 0i64;
    for (sid, status) in rows {
        let sid_str = sid.map(|u| u.to_string());
        let in_scope = sid_str.is_none() || sid_str.as_deref() == Some(site_id);
        if !in_scope {
            continue;
        }
        effective += 1;
        if sid_str.as_deref() == Some(site_id) {
            exclusive += 1;
        }
        if status.as_deref() == Some("published") {
            published += 1;
        }
    }
    (exclusive, effective, published)
}

/// GET /api/v1/sites
pub async fn list_sites(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;

    let ai_owned_expr =
        "(status = 'ai_active' OR (status = 'resolved' AND (resolved_by IS NULL OR resolved_by = 'ai')))";
    let sites_rows = sqlx::query(
        "SELECT * FROM sites WHERE tenant_id = $1::uuid ORDER BY is_demo ASC, created_at ASC",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;

    let kb_rows: Vec<Option<Vec<Uuid>>> = sqlx::query_scalar(
        "SELECT site_ids FROM knowledge_sources WHERE tenant_id = $1::uuid",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;

    let faq_rows_db = sqlx::query(
        "SELECT site_id, status FROM faq_documents
         WHERE tenant_id = $1::uuid AND status != 'archived'",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    let faq_rows: Vec<(Option<Uuid>, Option<String>)> = faq_rows_db
        .iter()
        .map(|r| {
            (
                r.try_get::<Option<Uuid>, _>("site_id").ok().flatten(),
                r.try_get::<Option<String>, _>("status").ok().flatten(),
            )
        })
        .collect();

    let kw_rows_db = sqlx::query(
        "SELECT site_id FROM business_keywords
         WHERE tenant_id = $1::uuid AND enabled = TRUE",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    let kw_rows: Vec<(Option<Uuid>, Option<String>)> = kw_rows_db
        .iter()
        .map(|r| {
            (
                r.try_get::<Option<Uuid>, _>("site_id").ok().flatten(),
                None,
            )
        })
        .collect();

    let conv_sql = format!(
        "SELECT site_id,
                COUNT(*)::int AS total,
                COUNT(*) FILTER (WHERE (created_at AT TIME ZONE '{BIZ_TZ}')::date = (NOW() AT TIME ZONE '{BIZ_TZ}')::date)::int AS today_total,
                COUNT(*) FILTER (WHERE {ai_owned_expr})::int AS ai_owned,
                COUNT(*) FILTER (WHERE status = 'handoff_pending')::int AS pending
         FROM conversations
         WHERE tenant_id = $1::uuid
         GROUP BY site_id"
    );
    let conv_rows = sqlx::query(&conv_sql)
        .bind(_actor.tenant_id.as_str())
        .fetch_all(&state.db)
        .await
        .map_err(internal_err)?;
    let mut conv_map: HashMap<String, (i64, i64, i64, i64)> = HashMap::new();
    for r in &conv_rows {
        let sid = r
            .try_get::<Option<Uuid>, _>("site_id")
            .ok()
            .flatten()
            .map(|u| u.to_string())
            .unwrap_or_default();
        let total = r.try_get::<Option<i32>, _>("total").ok().flatten().unwrap_or(0) as i64;
        let today = r
            .try_get::<Option<i32>, _>("today_total")
            .ok()
            .flatten()
            .unwrap_or(0) as i64;
        let ai_owned = r
            .try_get::<Option<i32>, _>("ai_owned")
            .ok()
            .flatten()
            .unwrap_or(0) as i64;
        let pending = r
            .try_get::<Option<i32>, _>("pending")
            .ok()
            .flatten()
            .unwrap_or(0) as i64;
        conv_map.insert(sid, (total, today, ai_owned, pending));
    }

    let proc_rows: Vec<Option<Vec<Uuid>>> = sqlx::query_scalar(
        "SELECT site_ids FROM procedures WHERE tenant_id = $1::uuid AND enabled = TRUE",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;

    let conn_rows: Vec<Option<Vec<Uuid>>> = sqlx::query_scalar(
        "SELECT site_ids FROM connectors WHERE tenant_id = $1::uuid AND enabled = TRUE",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;

    let lead_rows_db = sqlx::query(
        "SELECT site_id,
                COUNT(*) FILTER (WHERE status != 'invalid')::int AS valid_total,
                COUNT(*) FILTER (WHERE status = 'new')::int AS new_total
         FROM leads
         WHERE tenant_id = $1::uuid
         GROUP BY site_id",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    let mut lead_map: HashMap<String, (i64, i64)> = HashMap::new();
    for r in &lead_rows_db {
        let sid = r
            .try_get::<Option<Uuid>, _>("site_id")
            .ok()
            .flatten()
            .map(|u| u.to_string())
            .unwrap_or_default();
        let valid = r
            .try_get::<Option<i32>, _>("valid_total")
            .ok()
            .flatten()
            .unwrap_or(0) as i64;
        let new_count = r
            .try_get::<Option<i32>, _>("new_total")
            .ok()
            .flatten()
            .unwrap_or(0) as i64;
        lead_map.insert(sid, (valid, new_count));
    }

    let visitor_rows = sqlx::query(
        "SELECT site_id, COUNT(*)::int AS total
         FROM visitors
         WHERE tenant_id = $1::uuid
         GROUP BY site_id",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    let mut visitor_map: HashMap<String, i64> = HashMap::new();
    for r in &visitor_rows {
        let sid = r
            .try_get::<Option<Uuid>, _>("site_id")
            .ok()
            .flatten()
            .map(|u| u.to_string())
            .unwrap_or_default();
        let total = r.try_get::<Option<i32>, _>("total").ok().flatten().unwrap_or(0) as i64;
        visitor_map.insert(sid, total);
    }

    let domain_rows = sqlx::query(
        "SELECT * FROM site_faq_domains WHERE tenant_id = $1::uuid ORDER BY is_primary DESC, created_at ASC",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    let mut domains_by_site: HashMap<String, Vec<SiteFaqDomainInfo>> = HashMap::new();
    for r in &domain_rows {
        let info = format_domain_row(r);
        domains_by_site
            .entry(info.site_id.clone())
            .or_default()
            .push(info);
    }

    let chat_domain_rows = sqlx::query(
        "SELECT * FROM site_chat_domains WHERE tenant_id = $1::uuid ORDER BY is_primary DESC, created_at ASC",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    let mut chat_domains_by_site: HashMap<String, Vec<SiteFaqDomainInfo>> = HashMap::new();
    for r in &chat_domain_rows {
        let info = format_domain_row(r);
        chat_domains_by_site
            .entry(info.site_id.clone())
            .or_default()
            .push(info);
    }

    let prompt_rows = sqlx::query(
        "SELECT id, name, site_ids, is_default, enabled FROM agent_prompts WHERE tenant_id = $1::uuid",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    let mut prompts: Vec<PromptInfo> = Vec::new();
    for r in &prompt_rows {
        let site_ids: Option<Vec<String>> = r
            .try_get::<Option<Vec<Uuid>>, _>("site_ids")
            .ok()
            .flatten()
            .map(|v| v.into_iter().map(|u| u.to_string()).collect());
        prompts.push(PromptInfo {
            id: r
                .try_get::<Option<Uuid>, _>("id")
                .ok()
                .flatten()
                .map(|u| u.to_string())
                .unwrap_or_default(),
            name: r.try_get::<String, _>("name").unwrap_or_default(),
            site_ids,
            is_default: row_bool(r, "is_default"),
            enabled: row_bool(r, "enabled"),
        });
    }
    let prompt_by_id: HashMap<String, usize> = prompts
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id.clone(), i))
        .collect();
    let enabled_prompts: Vec<usize> = prompts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.enabled)
        .map(|(i, _)| i)
        .collect();
    let default_prompt_idx = enabled_prompts
        .iter()
        .copied()
        .find(|&i| prompts[i].is_default)
        .or_else(|| {
            enabled_prompts
                .iter()
                .copied()
                .find(|&i| match &prompts[i].site_ids {
                    None => true,
                    Some(v) => v.is_empty(),
                })
        });

    let platform = get_platform_settings(&state).await?;
    let platform_chat = get_platform_chat_settings(&state).await?;

    let mut items = Vec::new();
    for row in &sites_rows {
        let sid = row_opt_uuid_string(row, "id").unwrap_or_default();
        let (kb_exclusive, kb_effective) = count_array_scoped(&kb_rows, &sid);
        let (faqs_exclusive, faqs_effective, faqs_published) =
            count_nullable_scoped(&faq_rows, &sid);
        let (kws_exclusive, kws_effective, _) = count_nullable_scoped(&kw_rows, &sid);
        let (procs_exclusive, procs_effective) = count_array_scoped(&proc_rows, &sid);
        let (conns_exclusive, conns_effective) = count_array_scoped(&conn_rows, &sid);
        let (conv_total, conv_today, conv_ai, conv_pending) = conv_map
            .get(&sid)
            .copied()
            .unwrap_or((0, 0, 0, 0));
        let (leads_valid, leads_new) = lead_map.get(&sid).copied().unwrap_or((0, 0));
        let ai_rate = if conv_total > 0 {
            let raw = (conv_ai as f64 / conv_total as f64) * 100.0;
            let fixed = format!("{raw:.1}");
            fixed.parse::<f64>().ok()
        } else {
            None
        };

        let bound_prompt_idx = row_opt_uuid_string(row, "prompt_id")
            .and_then(|pid| prompt_by_id.get(&pid).copied());
        let scoped_prompt_idx = enabled_prompts.iter().copied().find(|&i| {
            prompts[i]
                .site_ids
                .as_ref()
                .map(|v| v.iter().any(|x| x == &sid))
                .unwrap_or(false)
        });
        let prompt_meta = if let Some(bi) = bound_prompt_idx.filter(|&i| prompts[i].enabled) {
            PromptMeta {
                bound_name: Some(prompts[bi].name.clone()),
                effective_name: Some(prompts[bi].name.clone()),
                effective_source: "site_bound".to_string(),
            }
        } else if let Some(si) = scoped_prompt_idx {
            PromptMeta {
                bound_name: bound_prompt_idx.map(|i| prompts[i].name.clone()),
                effective_name: Some(prompts[si].name.clone()),
                effective_source: "site_scoped".to_string(),
            }
        } else if let Some(di) = default_prompt_idx {
            PromptMeta {
                bound_name: bound_prompt_idx.map(|i| prompts[i].name.clone()),
                effective_name: Some(prompts[di].name.clone()),
                effective_source: "tenant_default".to_string(),
            }
        } else {
            PromptMeta {
                bound_name: None,
                effective_name: None,
                effective_source: "none".to_string(),
            }
        };

        let asset_counts = AssetCounts {
            knowledge: kb_effective,
            knowledge_exclusive: kb_exclusive,
            faqs: faqs_effective,
            faqs_exclusive: faqs_exclusive,
            faqs_published,
            keywords: kws_effective,
            keywords_exclusive: kws_exclusive,
            conversations: conv_total,
            conversations_today: conv_today,
            ai_rate,
            pending_handoff: conv_pending,
            leads: leads_valid,
            leads_new,
            visitors: visitor_map.get(&sid).copied().unwrap_or(0),
            procedures: procs_effective,
            procedures_exclusive: procs_exclusive,
            connectors: conns_effective,
            connectors_exclusive: conns_exclusive,
        };
        let domains = domains_by_site.get(&sid).cloned().unwrap_or_default();
        let chat_domains = chat_domains_by_site.get(&sid).cloned().unwrap_or_default();
        items.push(format_site_row(
            row,
            Some(&asset_counts),
            &domains,
            &platform.default_theme_key,
            Some(&prompt_meta),
            &chat_domains,
            Some(&platform_chat),
        ));
    }
    Ok(Json(json!({ "items": items })))
}

/// POST /api/v1/sites
pub async fn create_site(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let value = parse_json_body(&body)?;
    let parsed = match parse_create_site(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let clean_domain = normalize_allowed_domain_entry(&parsed.domain);
    if clean_domain.is_empty() {
        return Err(ApiError::BadRequest(
            "请输入有效的主域名，例如 www.example.com".into(),
        ));
    }
    let allowed_domains =
        normalize_allowed_domains_list(&[clean_domain.clone(), "127.0.0.1:8788".to_string()]);
    let platform = get_platform_settings(&state).await?;
    let platform_chat = get_platform_chat_settings(&state).await?;
    let site_key = format!("sk_live_{}", random_hex(4));
    let hmac_secret = format!("whsec_{}", random_hex(12));
    let marketing_config =
        normalize_marketing_config(None, &parsed.name, &parsed.chat_mode);
    let faq_config = normalize_site_faq_config(
        None,
        &parsed.name,
        &clean_domain,
        &platform.default_theme_key,
    );
    let welcome_text = match parsed.welcome {
        Some(w) if !w.is_empty() => w,
        _ => format!("您好，欢迎访问{}，请问有什么可以帮您？", parsed.name),
    };
    let chat_page_config = normalize_site_chat_page_config(
        None,
        &parsed.name,
        &parsed.chat_mode,
        &marketing_config,
        &welcome_text,
    );
    let brand_title = match parsed.brand_title {
        Some(b) if !b.is_empty() => b,
        _ => format!("{} AI 顾问", parsed.name),
    };
    let theme_json = json!({
        "shortName": js_slice(&parsed.name, 4),
        "themeColor": parsed.theme_color,
        "position": "right",
        "brandTitle": brand_title,
        "welcome": welcome_text,
        "quickPrompts": ["产品核心能力介绍", "如何快速接入？", "预约专家免费沟通"],
        "spaTracking": true,
        "hmacEnabled": false,
        "kbScope": parsed.kb_scope,
        "hostStyle": "corp",
        "routes": [
            { "path": "/", "title": format!("{} · 首页", parsed.name) },
            { "path": "/pricing", "title": format!("{} · 方案与报价", parsed.name) },
        ],
    });
    let marketing_json =
        serde_json::to_value(&marketing_config).unwrap_or_else(|_| json!({}));
    let faq_json = site_faq_config_to_json(&faq_config);

    let row = sqlx::query(
        "INSERT INTO sites (
           tenant_id, site_key, name, allowed_domains, hmac_secret_enc,
           theme_json, proactive_rules_json, chat_mode, marketing_config_json, faq_config_json, chat_page_config_json, status, is_demo
         )
         VALUES ($1::uuid, $2, $3, $4, $5, $6::jsonb, '[]'::jsonb, $7, $8::jsonb, $9::jsonb, $10::jsonb, 'active', FALSE)
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&site_key)
    .bind(&parsed.name)
    .bind(&allowed_domains)
    .bind(&hmac_secret)
    .bind(theme_json.to_string())
    .bind(&parsed.chat_mode)
    .bind(marketing_json.to_string())
    .bind(faq_json.to_string())
    .bind(chat_page_config.to_string())
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;
    let new_id = row_opt_uuid_string(&row, "id").unwrap_or_default();
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.create",
        "site",
        Some(&new_id),
        &format!("新增接入站点「{}」({})", parsed.name, parsed.domain),
        None,
        None,
    )
    .await;
    let item = format_site_row(
        &row,
        None,
        &[],
        &platform.default_theme_key,
        None,
        &[],
        Some(&platform_chat),
    );
    Ok(Json(json!({ "item": item })))
}

/// PATCH /api/v1/sites/:id
pub async fn update_site(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let value = parse_json_body(&body)?;
    let parsed = match parse_update_site(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };

    let existing = sqlx::query("SELECT * FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
    let bound_domains = load_site_domains(&state, actor.tenant_id.as_str(), &id).await?;
    let bound_chat_domains = load_site_chat_domains(&state, actor.tenant_id.as_str(), &id).await?;
    let platform = get_platform_settings(&state).await?;
    let platform_chat = get_platform_chat_settings(&state).await?;
    let Some(cur) = existing else {
        return Err(ApiError::NotFound("Site not found".into()));
    };

    let cur_theme = row_opt_json(&cur, "theme_json").unwrap_or_else(|| json!({}));
    let mut next_theme = cur_theme.as_object().cloned().unwrap_or_default();
    if let Some(theme_patch) = parsed.theme_json.as_ref() {
        for (k, v) in theme_patch {
            next_theme.insert(k.clone(), v.clone());
        }
    }
    let next_theme_value = Value::Object(next_theme.clone());
    let cur_name = row_opt_string(&cur, "name").unwrap_or_default();
    let next_name = match parsed.name {
        Some(n) => n.trim().to_string(),
        None => cur_name,
    };
    let next_domains: Vec<String> = match parsed.allowed_domains.as_ref() {
        Some(list) => normalize_allowed_domains_list(list),
        None => cur
            .try_get::<Option<Vec<String>>, _>("allowed_domains")
            .ok()
            .flatten()
            .unwrap_or_default(),
    };
    let next_status = match parsed.status {
        Some(s) => s,
        None => row_opt_string(&cur, "status").unwrap_or_default(),
    };
    let next_proactive = match parsed.proactive_rules_json.as_ref() {
        Some(v) => Value::Array(v.clone()),
        None => row_opt_json(&cur, "proactive_rules_json").unwrap_or_else(|| json!([])),
    };
    let cur_chat_mode = row_opt_string(&cur, "chat_mode");
    let next_chat_mode = match parsed.chat_mode.as_deref() {
        Some(m) => normalize_chat_mode_str(Some(m)),
        None => normalize_chat_mode_str(cur_chat_mode.as_deref()),
    };
    let cur_marketing = row_opt_json(&cur, "marketing_config_json");
    let merged_marketing = match parsed.marketing_config_json.as_ref() {
        Some(patch) => {
            let base = cur_marketing
                .as_ref()
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            let merged = merge_value_maps(base, patch);
            normalize_marketing_config(
                Some(&Value::Object(merged)),
                &next_name,
                next_chat_mode,
            )
        }
        None => normalize_marketing_config(
            cur_marketing.as_ref(),
            &next_name,
            next_chat_mode,
        ),
    };
    let primary_site_domain = next_domains.first().cloned().unwrap_or_default();
    let cur_faq = row_opt_json(&cur, "faq_config_json");
    let merged_faq_config = match parsed.faq_config_json.as_ref() {
        Some(patch) => validate_and_merge_faq_config(
            cur_faq.as_ref(),
            patch,
            &next_name,
            &primary_site_domain,
            &bound_domains,
            &platform.default_theme_key,
        )?,
        None => normalize_site_faq_config(
            cur_faq.as_ref(),
            &next_name,
            &primary_site_domain,
            &platform.default_theme_key,
        ),
    };
    let theme_welcome = next_theme_value
        .get("welcome")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let cur_chat_page = row_opt_json(&cur, "chat_page_config_json");
    let merged_chat_page_config = match parsed.chat_page_config_json.as_ref() {
        Some(patch) => validate_and_merge_chat_page_config(
            cur_chat_page.as_ref(),
            patch,
            &next_name,
            next_chat_mode,
            &merged_marketing,
            theme_welcome,
            &bound_chat_domains,
        )?,
        None => normalize_site_chat_page_config(
            cur_chat_page.as_ref(),
            &next_name,
            next_chat_mode,
            &merged_marketing,
            theme_welcome,
        ),
    };

    let cur_prompt_id = row_opt_uuid_string(&cur, "prompt_id");
    let mut next_prompt_id: Option<String> = match parsed.prompt_id.as_ref() {
        Some(v) => v.clone(),
        None => cur_prompt_id,
    };
    let mut updated_prompt_name: Option<String> = None;
    if let Some(pid) = next_prompt_id.clone() {
        let p_row = sqlx::query(
            "SELECT id, name FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
        )
        .bind(&pid)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
        match p_row {
            None => {
                if parsed.prompt_id.is_some() {
                    return Err(ApiError::BadRequest(
                        "指定的提示词模板不存在或已被删除".into(),
                    ));
                }
                next_prompt_id = None;
            }
            Some(pr) => {
                updated_prompt_name = Some(pr.try_get::<String, _>("name").unwrap_or_default());
            }
        }
    }

    let updated = sqlx::query(
        "UPDATE sites
         SET name = $1, allowed_domains = $2, status = $3, theme_json = $4::jsonb,
             proactive_rules_json = $5::jsonb, chat_mode = $6, marketing_config_json = $7::jsonb,
             faq_config_json = $8::jsonb, chat_page_config_json = $9::jsonb, prompt_id = $10::uuid,
             is_demo = $11::boolean, updated_at = NOW()
         WHERE id = $12::uuid AND tenant_id = $13::uuid
         RETURNING *",
    )
    .bind(&next_name)
    .bind(&next_domains)
    .bind(&next_status)
    .bind(next_theme_value.to_string())
    .bind(next_proactive.to_string())
    .bind(next_chat_mode)
    .bind(serde_json::to_value(&merged_marketing).unwrap_or_else(|_| json!({})).to_string())
    .bind(site_faq_config_to_json(&merged_faq_config).to_string())
    .bind(merged_chat_page_config.to_string())
    .bind(next_prompt_id.as_deref())
    .bind(parsed.is_demo)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;

    let faq_domain_names: Vec<String> = bound_domains.iter().map(|d| d.domain.clone()).collect();
    let chat_domain_names: Vec<String> =
        bound_chat_domains.iter().map(|d| d.domain.clone()).collect();
    invalidate_domains_cache(&state, &faq_domain_names).await;
    invalidate_chat_domains_cache(&state, &chat_domain_names).await;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.update",
        "site",
        Some(&id),
        &format!("更新站点「{next_name}」配置"),
        None,
        None,
    )
    .await;

    let prompt_meta = updated_prompt_name
        .clone()
        .filter(|s| !s.is_empty())
        .map(|name| PromptMeta {
            bound_name: Some(name.clone()),
            effective_name: Some(name),
            effective_source: "site_bound".to_string(),
        });
    let item = format_site_row(
        &updated,
        None,
        &bound_domains,
        &platform.default_theme_key,
        prompt_meta.as_ref(),
        &bound_chat_domains,
        Some(&platform_chat),
    );
    Ok(Json(json!({ "item": item })))
}

// ---- site FAQ config handlers ----

/// GET /api/v1/sites/:id/faq-config
pub async fn get_site_faq_config(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let site_row = sqlx::query(
        "SELECT id, site_key, name, allowed_domains, faq_config_json
         FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let domains = load_site_domains(&state, _actor.tenant_id.as_str(), &id).await?;
    let platform = get_platform_settings(&state).await?;
    let Some(site) = site_row else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let site_id = row_opt_uuid_string(&site, "id").unwrap_or_default();
    let site_key = row_opt_string(&site, "site_key").unwrap_or_default();
    let site_name = row_opt_string(&site, "name").unwrap_or_default();
    let allowed: Vec<String> = site
        .try_get::<Option<Vec<String>>, _>("allowed_domains")
        .ok()
        .flatten()
        .unwrap_or_default();
    let faq_json = row_opt_json(&site, "faq_config_json");
    let faq_config = normalize_site_faq_config(
        faq_json.as_ref(),
        &site_name,
        allowed.first().map(|s| s.as_str()).unwrap_or(""),
        &platform.default_theme_key,
    );
    let domain_values: Vec<Value> = domains.iter().map(domain_info_to_json).collect();
    Ok(Json(json!({
        "siteId": site_id,
        "siteKey": site_key,
        "siteName": site_name,
        "cnameTarget": platform.cname_target,
        "faqConfig": site_faq_config_to_json(&faq_config),
        "domains": domain_values,
    })))
}

/// PATCH /api/v1/sites/:id/faq-config
pub async fn update_site_faq_config(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    let value = parse_json_body(&body)?;
    let patch = match &value {
        Value::Object(m) => {
            let mut errs = ZodErrors::default();
            let parsed = parse_faq_config_patch_obj(m, &mut errs);
            if !errs.ok() {
                return Err(flatten_error(errs));
            }
            parsed
        }
        other => {
            let mut errs = ZodErrors::default();
            errs.add_form(format!("Expected object, received {}", type_name(other)));
            return Err(flatten_error(errs));
        }
    };
    let site_row = sqlx::query("SELECT * FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
    let domains = load_site_domains(&state, actor.tenant_id.as_str(), &id).await?;
    let platform = get_platform_settings(&state).await?;
    let Some(site) = site_row else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let site_name = row_opt_string(&site, "name").unwrap_or_default();
    let allowed: Vec<String> = site
        .try_get::<Option<Vec<String>>, _>("allowed_domains")
        .ok()
        .flatten()
        .unwrap_or_default();
    let site_faq_json = row_opt_json(&site, "faq_config_json");
    let next_config = validate_and_merge_faq_config(
        site_faq_json.as_ref(),
        &patch,
        &site_name,
        allowed.first().map(|s| s.as_str()).unwrap_or(""),
        &domains,
        &platform.default_theme_key,
    )?;

    let updated = sqlx::query(
        "UPDATE sites SET faq_config_json = $1::jsonb, updated_at = NOW()
         WHERE id = $2::uuid AND tenant_id = $3::uuid
         RETURNING *",
    )
    .bind(site_faq_config_to_json(&next_config).to_string())
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;
    let domain_names: Vec<String> = domains.iter().map(|d| d.domain.clone()).collect();
    invalidate_domains_cache(&state, &domain_names).await;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.faq_config.update",
        "site",
        Some(&id),
        &format!(
            "更新站点「{site_name}」FAQ 前台与主题配置（portal={}, theme={}）",
            if next_config.portal_enabled { "开" } else { "关" },
            next_config.theme_key
        ),
        None,
        None,
    )
    .await;

    let domain_values: Vec<Value> = domains.iter().map(domain_info_to_json).collect();
    let item = format_site_row(
        &updated,
        None,
        &domains,
        &platform.default_theme_key,
        None,
        &[],
        None,
    );
    Ok(Json(json!({
        "siteId": id,
        "faqConfig": site_faq_config_to_json(&next_config),
        "domains": domain_values,
        "item": item,
    })))
}

// ---- FAQ domain handlers ----

/// GET /api/v1/sites/:id/faq-domains
pub async fn list_faq_domains(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let site_row = sqlx::query("SELECT id, name FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
    let domains = load_site_domains(&state, _actor.tenant_id.as_str(), &id).await?;
    let platform = get_platform_settings(&state).await?;
    if site_row.is_none() {
        return Err(ApiError::NotFound("Site not found".into()));
    }
    let items: Vec<Value> = domains.iter().map(domain_info_to_json).collect();
    Ok(Json(json!({
        "siteId": id,
        "cnameTarget": platform.cname_target,
        "items": items,
    })))
}

/// POST /api/v1/sites/:id/faq-domains
pub async fn add_faq_domain(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let value = parse_json_body(&body)?;
    let parsed = match parse_add_faq_domain(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let site_row = sqlx::query(
        "SELECT id, name, faq_config_json FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(site) = site_row else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let site_name = row_opt_string(&site, "name").unwrap_or_default();
    let normalized_domain = normalize_and_validate_custom_domain(&parsed.domain)?;

    let site_faq_cfg = row_opt_json(&site, "faq_config_json").unwrap_or_else(|| json!({}));
    if let Some(redirect_url) = site_faq_cfg
        .get("redirectUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        validate_redirect_url(&redirect_url, &[normalized_domain.clone()])?;
    }

    let dup = sqlx::query(
        "SELECT d.id, d.site_id, s.name AS site_name, 'FAQ' AS kind
         FROM site_faq_domains d
         JOIN sites s ON s.id = d.site_id
         WHERE d.domain = $1
         UNION ALL
         SELECT cd.id, cd.site_id, s.name AS site_name, '独立客服' AS kind
         FROM site_chat_domains cd
         JOIN sites s ON s.id = cd.site_id
         WHERE cd.domain = $1
         LIMIT 1",
    )
    .bind(&normalized_domain)
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    if let Some(dup_row) = dup {
        let dup_site_name = row_opt_string(&dup_row, "site_name").unwrap_or_default();
        let dup_kind = row_opt_string(&dup_row, "kind").unwrap_or_default();
        return Err(ApiError::BadRequest(format!(
            "域名 {normalized_domain} 已被站点「{dup_site_name}」绑定为{dup_kind}域名，请勿重复绑定"
        )));
    }

    let existing_domains = load_site_domains(&state, actor.tenant_id.as_str(), &id).await?;
    let should_be_primary = parsed.is_primary == Some(true) || existing_domains.is_empty();

    let mut tx = state.db.begin().await.map_err(internal_err)?;
    if should_be_primary {
        sqlx::query("UPDATE site_faq_domains SET is_primary = FALSE, updated_at = NOW() WHERE site_id = $1::uuid")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(internal_err)?;
    }
    let ins = sqlx::query(
        "INSERT INTO site_faq_domains (
           tenant_id, site_id, domain, is_primary, protocol, dns_record_type, verification_status
         ) VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, 'pending')
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&id)
    .bind(&normalized_domain)
    .bind(should_be_primary)
    .bind(&parsed.protocol)
    .bind(&parsed.dns_record_type)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal_err)?;
    tx.commit().await.map_err(internal_err)?;
    invalidate_domains_cache(&state, &[normalized_domain.clone()]).await;

    let ins_id = row_opt_uuid_string(&ins, "id").unwrap_or_default();
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.faq_domain.add",
        "site_faq_domain",
        Some(&ins_id),
        &format!("为站点「{site_name}」绑定独立 FAQ 域名 {normalized_domain}"),
        None,
        None,
    )
    .await;
    let item = domain_info_to_json(&format_domain_row(&ins));
    Ok(Json(json!({ "item": item })))
}

/// POST /api/v1/sites/:id/faq-domains/:domainId/verify
pub async fn verify_faq_domain(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, domain_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    let dom_row = sqlx::query(
        "SELECT * FROM site_faq_domains WHERE id = $1::uuid AND site_id = $2::uuid AND tenant_id = $3::uuid",
    )
    .bind(&domain_id)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let platform = get_platform_settings(&state).await?;
    let Some(row) = dom_row else {
        return Err(ApiError::NotFound("域名绑定记录不存在".into()));
    };
    let domain = row_opt_string(&row, "domain").unwrap_or_default();
    let expected_target = platform.cname_target.trim_end_matches('.').to_lowercase();
    let mut resolved_targets: Vec<String> = Vec::new();
    let mut verified = false;
    let mut last_error: Option<String> = None;

    if let Ok(cnames) = resolve_cname(&domain).await {
        for c in cnames {
            let clean = c.trim_end_matches('.').to_lowercase();
            resolved_targets.push(format!("CNAME:{clean}"));
            if clean == expected_target || clean.ends_with(&format!(".{expected_target}")) {
                verified = true;
            }
        }
    }
    match resolve4(&domain).await {
        Ok(ips) => {
            for ip in &ips {
                resolved_targets.push(format!("A:{ip}"));
            }
            let dns_record_type = row_opt_string(&row, "dns_record_type").unwrap_or_default();
            if !verified && !ips.is_empty() && dns_record_type == "A" {
                verified = true;
            }
            if !verified && !ips.is_empty() && !expected_target.is_empty() {
                if let Ok(target_ips) = resolve4(&expected_target).await {
                    if ips.iter().any(|ip| target_ips.contains(ip)) {
                        verified = true;
                    }
                }
            }
        }
        Err(err) => {
            if resolved_targets.is_empty() {
                last_error = Some(format!("未检测到有效 DNS 解析记录（{err}）"));
            }
        }
    }
    if !verified && last_error.is_none() {
        last_error = Some(format!(
            "已解析到 {}，但与预期 CNAME 目标 ({expected_target}) 不一致",
            resolved_targets.join(", ")
        ));
    }
    let next_status = if verified { "verified" } else { "failed" };
    let updated = sqlx::query(
        "UPDATE site_faq_domains
         SET verification_status = $1, resolved_targets = $2, last_checked_at = NOW(), last_error = $3, updated_at = NOW()
         WHERE id = $4::uuid
         RETURNING *",
    )
    .bind(next_status)
    .bind(&resolved_targets)
    .bind(last_error.as_deref())
    .bind(&domain_id)
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;
    invalidate_domains_cache(&state, &[domain.clone()]).await;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.faq_domain.verify",
        "site_faq_domain",
        Some(&domain_id),
        &format!("检测 FAQ 域名 {domain} 解析状态：{next_status}"),
        None,
        None,
    )
    .await;
    let item = domain_info_to_json(&format_domain_row(&updated));
    Ok(Json(json!({
        "item": item,
        "expectedTarget": expected_target,
        "verified": verified,
    })))
}

/// POST /api/v1/sites/:id/faq-domains/:domainId/set-primary
pub async fn set_primary_faq_domain(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, domain_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let existing = sqlx::query(
        "SELECT id, domain FROM site_faq_domains WHERE id = $1::uuid AND site_id = $2::uuid AND tenant_id = $3::uuid",
    )
    .bind(&domain_id)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(existing_row) = existing else {
        return Err(ApiError::NotFound("域名绑定记录不存在".into()));
    };
    let existing_domain = row_opt_string(&existing_row, "domain").unwrap_or_default();
    let all_domains = load_site_domains(&state, actor.tenant_id.as_str(), &id).await?;

    let mut tx = state.db.begin().await.map_err(internal_err)?;
    sqlx::query("UPDATE site_faq_domains SET is_primary = FALSE, updated_at = NOW() WHERE site_id = $1::uuid")
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(internal_err)?;
    let updated = sqlx::query(
        "UPDATE site_faq_domains SET is_primary = TRUE, updated_at = NOW() WHERE id = $1::uuid RETURNING *",
    )
    .bind(&domain_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal_err)?;
    tx.commit().await.map_err(internal_err)?;
    let domain_names: Vec<String> = all_domains.iter().map(|d| d.domain.clone()).collect();
    invalidate_domains_cache(&state, &domain_names).await;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.faq_domain.set_primary",
        "site_faq_domain",
        Some(&domain_id),
        &format!("设置 {existing_domain} 为站点 FAQ 主域名"),
        None,
        None,
    )
    .await;
    let item = domain_info_to_json(&format_domain_row(&updated));
    Ok(Json(json!({ "item": item })))
}

/// DELETE /api/v1/sites/:id/faq-domains/:domainId
pub async fn delete_faq_domain(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, domain_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let del = sqlx::query(
        "DELETE FROM site_faq_domains WHERE id = $1::uuid AND site_id = $2::uuid AND tenant_id = $3::uuid RETURNING domain, is_primary",
    )
    .bind(&domain_id)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(del_row) = del else {
        return Err(ApiError::NotFound("域名绑定记录不存在".into()));
    };
    let deleted_domain = row_opt_string(&del_row, "domain").unwrap_or_default();
    if row_bool(&del_row, "is_primary") {
        sqlx::query(
            "UPDATE site_faq_domains
             SET is_primary = TRUE, updated_at = NOW()
             WHERE id = (
               SELECT id FROM site_faq_domains WHERE site_id = $1::uuid ORDER BY created_at ASC LIMIT 1
             )",
        )
        .bind(&id)
        .execute(&state.db)
        .await
        .map_err(internal_err)?;
    }
    invalidate_domains_cache(&state, &[deleted_domain.clone()]).await;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.faq_domain.delete",
        "site_faq_domain",
        Some(&domain_id),
        &format!("解绑站点 FAQ 域名 {deleted_domain}"),
        None,
        None,
    )
    .await;
    Ok(Json(json!({
        "deleted": true,
        "id": domain_id,
        "domain": deleted_domain,
    })))
}

// ---- standalone chat domain handlers ----

/// GET /api/v1/sites/:id/chat-domains
pub async fn list_chat_domains(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let site_row = sqlx::query("SELECT id, name FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
    let domains = load_site_chat_domains(&state, _actor.tenant_id.as_str(), &id).await?;
    let platform_chat = get_platform_chat_settings(&state).await?;
    if site_row.is_none() {
        return Err(ApiError::NotFound("Site not found".into()));
    }
    let cname_target = platform_chat
        .get("cnameTarget")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let items: Vec<Value> = domains.iter().map(domain_info_to_json).collect();
    Ok(Json(json!({
        "siteId": id,
        "cnameTarget": cname_target,
        "items": items,
    })))
}

/// POST /api/v1/sites/:id/chat-domains
pub async fn add_chat_domain(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let value = parse_json_body(&body)?;
    let parsed = match parse_add_faq_domain(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let site_row = sqlx::query(
        "SELECT id, name, chat_page_config_json FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(site) = site_row else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let site_name = row_opt_string(&site, "name").unwrap_or_default();
    let normalized_domain = normalize_and_validate_custom_domain(&parsed.domain)?;
    let cur_chat_cfg = row_opt_json(&site, "chat_page_config_json").unwrap_or_else(|| json!({}));
    if let Some(custom_url) = cur_chat_cfg
        .get("customUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        validate_chat_custom_url(&custom_url, &[normalized_domain.clone()])?;
    }

    let dup = sqlx::query(
        "SELECT d.id, d.site_id, s.name AS site_name, '独立客服' AS kind
         FROM site_chat_domains d
         JOIN sites s ON s.id = d.site_id
         WHERE d.domain = $1
         UNION ALL
         SELECT fd.id, fd.site_id, s.name AS site_name, 'FAQ' AS kind
         FROM site_faq_domains fd
         JOIN sites s ON s.id = fd.site_id
         WHERE fd.domain = $1
         LIMIT 1",
    )
    .bind(&normalized_domain)
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    if let Some(dup_row) = dup {
        let dup_site_name = row_opt_string(&dup_row, "site_name").unwrap_or_default();
        let dup_kind = row_opt_string(&dup_row, "kind").unwrap_or_default();
        return Err(ApiError::BadRequest(format!(
            "域名 {normalized_domain} 已被站点「{dup_site_name}」绑定为{dup_kind}域名，请勿重复绑定"
        )));
    }

    let existing_domains = load_site_chat_domains(&state, actor.tenant_id.as_str(), &id).await?;
    let should_be_primary = parsed.is_primary == Some(true) || existing_domains.is_empty();

    let mut tx = state.db.begin().await.map_err(internal_err)?;
    if should_be_primary {
        sqlx::query("UPDATE site_chat_domains SET is_primary = FALSE, updated_at = NOW() WHERE site_id = $1::uuid")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(internal_err)?;
    }
    let ins = sqlx::query(
        "INSERT INTO site_chat_domains (
           tenant_id, site_id, domain, is_primary, protocol, dns_record_type, verification_status
         ) VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, 'pending')
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&id)
    .bind(&normalized_domain)
    .bind(should_be_primary)
    .bind(&parsed.protocol)
    .bind(&parsed.dns_record_type)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal_err)?;
    tx.commit().await.map_err(internal_err)?;
    invalidate_chat_domains_cache(&state, &[normalized_domain.clone()]).await;

    let ins_id = row_opt_uuid_string(&ins, "id").unwrap_or_default();
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.chat_domain.add",
        "site_chat_domain",
        Some(&ins_id),
        &format!("为站点「{site_name}」绑定独立客服域名 {normalized_domain}"),
        None,
        None,
    )
    .await;
    let item = domain_info_to_json(&format_domain_row(&ins));
    Ok(Json(json!({ "item": item })))
}

/// POST /api/v1/sites/:id/chat-domains/:domainId/verify
pub async fn verify_chat_domain(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, domain_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    let dom_row = sqlx::query(
        "SELECT * FROM site_chat_domains WHERE id = $1::uuid AND site_id = $2::uuid AND tenant_id = $3::uuid",
    )
    .bind(&domain_id)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let platform_chat = get_platform_chat_settings(&state).await?;
    let Some(row) = dom_row else {
        return Err(ApiError::NotFound("独立客服域名记录不存在".into()));
    };
    let cname_target = platform_chat
        .get("cnameTarget")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let domain = row_opt_string(&row, "domain").unwrap_or_default();
    let expected_target = cname_target.trim_end_matches('.').to_lowercase();
    let mut resolved_targets: Vec<String> = Vec::new();
    let mut verified = false;
    let mut last_error: Option<String> = None;

    if let Ok(cnames) = resolve_cname(&domain).await {
        for c in cnames {
            let clean = c.trim_end_matches('.').to_lowercase();
            resolved_targets.push(format!("CNAME:{clean}"));
            if clean == expected_target || clean.ends_with(&format!(".{expected_target}")) {
                verified = true;
            }
        }
    }
    match resolve4(&domain).await {
        Ok(ips) => {
            for ip in &ips {
                resolved_targets.push(format!("A:{ip}"));
            }
            let dns_record_type = row_opt_string(&row, "dns_record_type").unwrap_or_default();
            if !verified && !ips.is_empty() && dns_record_type == "A" {
                verified = true;
            }
            if !verified && !ips.is_empty() && !expected_target.is_empty() {
                if let Ok(target_ips) = resolve4(&expected_target).await {
                    if ips.iter().any(|ip| target_ips.contains(ip)) {
                        verified = true;
                    }
                }
            }
        }
        Err(err) => {
            if resolved_targets.is_empty() {
                last_error = Some(format!("未检测到有效 DNS 解析记录（{err}）"));
            }
        }
    }
    if !verified && last_error.is_none() {
        last_error = Some(format!(
            "已解析到 {}，但与预期 CNAME 目标 ({expected_target}) 不一致",
            resolved_targets.join(", ")
        ));
    }
    let next_status = if verified { "verified" } else { "failed" };
    let updated = sqlx::query(
        "UPDATE site_chat_domains
         SET verification_status = $1, resolved_targets = $2, last_checked_at = NOW(), last_error = $3, updated_at = NOW()
         WHERE id = $4::uuid
         RETURNING *",
    )
    .bind(next_status)
    .bind(&resolved_targets)
    .bind(last_error.as_deref())
    .bind(&domain_id)
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;
    invalidate_chat_domains_cache(&state, &[domain.clone()]).await;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.chat_domain.verify",
        "site_chat_domain",
        Some(&domain_id),
        &format!("检测独立客服域名 {domain} 解析状态：{next_status}"),
        None,
        None,
    )
    .await;
    let item = domain_info_to_json(&format_domain_row(&updated));
    Ok(Json(json!({
        "item": item,
        "expectedTarget": expected_target,
        "verified": verified,
    })))
}

/// POST /api/v1/sites/:id/chat-domains/:domainId/set-primary
pub async fn set_primary_chat_domain(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, domain_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let existing = sqlx::query(
        "SELECT id, domain FROM site_chat_domains WHERE id = $1::uuid AND site_id = $2::uuid AND tenant_id = $3::uuid",
    )
    .bind(&domain_id)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(existing_row) = existing else {
        return Err(ApiError::NotFound("独立客服域名记录不存在".into()));
    };
    let existing_domain = row_opt_string(&existing_row, "domain").unwrap_or_default();
    let all_domains = load_site_chat_domains(&state, actor.tenant_id.as_str(), &id).await?;

    let mut tx = state.db.begin().await.map_err(internal_err)?;
    sqlx::query("UPDATE site_chat_domains SET is_primary = FALSE, updated_at = NOW() WHERE site_id = $1::uuid")
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(internal_err)?;
    let updated = sqlx::query(
        "UPDATE site_chat_domains SET is_primary = TRUE, updated_at = NOW() WHERE id = $1::uuid RETURNING *",
    )
    .bind(&domain_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal_err)?;
    tx.commit().await.map_err(internal_err)?;
    let domain_names: Vec<String> = all_domains.iter().map(|d| d.domain.clone()).collect();
    invalidate_chat_domains_cache(&state, &domain_names).await;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.chat_domain.set_primary",
        "site_chat_domain",
        Some(&domain_id),
        &format!("设置 {existing_domain} 为站点独立客服主域名"),
        None,
        None,
    )
    .await;
    let item = domain_info_to_json(&format_domain_row(&updated));
    Ok(Json(json!({ "item": item })))
}

/// DELETE /api/v1/sites/:id/chat-domains/:domainId
pub async fn delete_chat_domain(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, domain_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let del = sqlx::query(
        "DELETE FROM site_chat_domains WHERE id = $1::uuid AND site_id = $2::uuid AND tenant_id = $3::uuid RETURNING domain, is_primary",
    )
    .bind(&domain_id)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(del_row) = del else {
        return Err(ApiError::NotFound("独立客服域名记录不存在".into()));
    };
    let deleted_domain = row_opt_string(&del_row, "domain").unwrap_or_default();
    if row_bool(&del_row, "is_primary") {
        sqlx::query(
            "UPDATE site_chat_domains
             SET is_primary = TRUE, updated_at = NOW()
             WHERE id = (
               SELECT id FROM site_chat_domains WHERE site_id = $1::uuid ORDER BY created_at ASC LIMIT 1
             )",
        )
        .bind(&id)
        .execute(&state.db)
        .await
        .map_err(internal_err)?;
    }
    invalidate_chat_domains_cache(&state, &[deleted_domain.clone()]).await;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.chat_domain.delete",
        "site_chat_domain",
        Some(&domain_id),
        &format!("解绑站点独立客服域名 {deleted_domain}"),
        None,
        None,
    )
    .await;
    Ok(Json(json!({
        "deleted": true,
        "id": domain_id,
        "domain": deleted_domain,
    })))
}

/// POST /api/v1/sites/:id/rotate-secret
pub async fn rotate_secret(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let next_secret = format!("whsec_{}", random_hex(12));
    let res = sqlx::query(
        "UPDATE sites SET hmac_secret_enc = $1, updated_at = NOW() WHERE id = $2::uuid AND tenant_id = $3::uuid RETURNING *",
    )
    .bind(&next_secret)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(row) = res else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let site_name = row_opt_string(&row, "name").unwrap_or_default();
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "sites.rotate_secret",
        "site",
        Some(&id),
        &format!("轮换站点「{site_name}」HMAC 签名密钥"),
        None,
        None,
    )
    .await;
    let item = format_site_row(&row, None, &[], "default", None, &[], None);
    Ok(Json(json!({ "item": item })))
}

/// DELETE /api/v1/sites/:id?exclusiveAssets=delete|keep_global
pub async fn delete_site(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::tenant::require_tenant_owner_role(&actor)?;
    let raw = query
        .get("exclusiveAssets")
        .map(|s| s.as_str())
        .unwrap_or("delete");
    let strategy = if raw == "keep_global" {
        "keep_global"
    } else {
        "delete"
    };
    let result = delete_site_safely(&state, &id, strategy, &actor).await?;
    Ok(Json(result))
}

// ---- site diagnostics ----

fn check_json(
    key: &str,
    label: &str,
    status: &str,
    detail: String,
    action_tab: Option<&str>,
    action_path: Option<&str>,
    action_label: Option<&str>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("key".into(), json!(key));
    obj.insert("label".into(), json!(label));
    obj.insert("status".into(), json!(status));
    obj.insert("detail".into(), json!(detail));
    if let Some(v) = action_tab {
        obj.insert("actionTab".into(), json!(v));
    }
    if let Some(v) = action_path {
        obj.insert("actionPath".into(), json!(v));
    }
    if let Some(v) = action_label {
        obj.insert("actionLabel".into(), json!(v));
    }
    Value::Object(obj)
}

/// GET /api/v1/sites/:id/diagnostics
pub async fn get_site_diagnostics(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    if !is_uuid_like(&id) {
        return Err(ApiError::BadRequest("Invalid site id format".into()));
    }

    let site_row = sqlx::query("SELECT * FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
    let domains = load_site_domains(&state, _actor.tenant_id.as_str(), &id).await?;
    let chat_domains = load_site_chat_domains(&state, _actor.tenant_id.as_str(), &id).await?;

    let kb_row = sqlx::query(
        "SELECT COUNT(*)::int AS total,
                COUNT(*) FILTER (WHERE sync_status = 'synced')::int AS synced
         FROM knowledge_sources
         WHERE tenant_id = $1::uuid AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)",
    )
    .bind(_actor.tenant_id.as_str())
    .bind(&id)
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;

    let faq_row = sqlx::query(
        "SELECT COUNT(*) FILTER (WHERE status = 'published')::int AS published
         FROM faq_documents
         WHERE tenant_id = $1::uuid AND (site_id = $2::uuid OR site_id IS NULL)",
    )
    .bind(_actor.tenant_id.as_str())
    .bind(&id)
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;

    let route_row = sqlx::query(
        "SELECT scene, primary_provider_id, primary_model, enabled
         FROM ai_scene_routes
         WHERE tenant_id = $1::uuid AND (site_id = $2::uuid OR site_id IS NULL) AND scene = 'chat_reply'
         ORDER BY site_id NULLS LAST
         LIMIT 1",
    )
    .bind(_actor.tenant_id.as_str())
    .bind(&id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;

    let provider_row = sqlx::query(
        "SELECT COUNT(*) FILTER (WHERE enabled = TRUE)::int AS enabled_cnt,
                COUNT(*) FILTER (WHERE enabled = TRUE AND health_status = 'healthy')::int AS healthy_cnt
         FROM ai_providers
         WHERE tenant_id = $1::uuid",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;

    let conv_row = sqlx::query(
        "SELECT COUNT(*)::int AS total FROM conversations WHERE tenant_id = $1::uuid AND site_id = $2::uuid",
    )
    .bind(_actor.tenant_id.as_str())
    .bind(&id)
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;

    let prompt_rows = sqlx::query(
        "SELECT id, name, site_ids, is_default, enabled
         FROM agent_prompts
         WHERE tenant_id = $1::uuid AND enabled = TRUE
         ORDER BY is_default DESC, updated_at DESC",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    let mut prompts: Vec<PromptInfo> = Vec::new();
    for r in &prompt_rows {
        let site_ids: Option<Vec<String>> = r
            .try_get::<Option<Vec<Uuid>>, _>("site_ids")
            .ok()
            .flatten()
            .map(|v| v.into_iter().map(|u| u.to_string()).collect());
        prompts.push(PromptInfo {
            id: r
                .try_get::<Option<Uuid>, _>("id")
                .ok()
                .flatten()
                .map(|u| u.to_string())
                .unwrap_or_default(),
            name: r.try_get::<String, _>("name").unwrap_or_default(),
            site_ids,
            is_default: row_bool(r, "is_default"),
            enabled: row_bool(r, "enabled"),
        });
    }

    let Some(site) = site_row else {
        return Err(ApiError::NotFound("Site not found".into()));
    };

    let site_id = row_opt_uuid_string(&site, "id").unwrap_or_default();
    let site_key = row_opt_string(&site, "site_key").unwrap_or_default();
    let site_name = row_opt_string(&site, "name").unwrap_or_default();
    let site_status = row_opt_string(&site, "status").unwrap_or_default();
    let theme_json = row_opt_json(&site, "theme_json").unwrap_or_else(|| json!({}));
    let theme = theme_json.as_object();
    let raw_allowed: Vec<String> = site
        .try_get::<Option<Vec<String>>, _>("allowed_domains")
        .ok()
        .flatten()
        .unwrap_or_default();
    let allowed_domains = normalize_allowed_domains_list(&raw_allowed);
    let installation = build_installation_telemetry(&site);
    let widget_info = resolve_widget_release_info();
    let kb_total = kb_row.try_get::<Option<i32>, _>("total").ok().flatten().unwrap_or(0);
    let kb_synced = kb_row
        .try_get::<Option<i32>, _>("synced")
        .ok()
        .flatten()
        .unwrap_or(0);
    let faq_published = faq_row
        .try_get::<Option<i32>, _>("published")
        .ok()
        .flatten()
        .unwrap_or(0);

    let chat_route = route_row.as_ref();
    let llm_configured = chat_route
        .map(|r| {
            row_bool(r, "enabled")
                && r.try_get::<Option<Uuid>, _>("primary_provider_id")
                    .ok()
                    .flatten()
                    .is_some()
                && row_opt_string(r, "primary_model")
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
        })
        .unwrap_or(false);
    let chat_primary_model = chat_route
        .and_then(|r| row_opt_string(r, "primary_model"))
        .unwrap_or_default();
    let providers_enabled = provider_row
        .try_get::<Option<i32>, _>("enabled_cnt")
        .ok()
        .flatten()
        .unwrap_or(0);
    let conv_total = conv_row
        .try_get::<Option<i32>, _>("total")
        .ok()
        .flatten()
        .unwrap_or(0);

    let has_prod_domain = allowed_domains.iter().any(|d| {
        if d == "*" {
            return false;
        }
        let lower = d.to_lowercase();
        !(d.starts_with("127.0.0.1") || lower.starts_with("localhost"))
    });
    let has_wildcard_all = allowed_domains.iter().any(|d| d == "*");

    let site_prompt_id = row_opt_uuid_string(&site, "prompt_id");
    let bound_prompt_idx = site_prompt_id
        .as_ref()
        .and_then(|pid| prompts.iter().position(|p| &p.id == pid));
    let fallback_prompt_idx = bound_prompt_idx
        .or_else(|| {
            prompts.iter().position(|p| {
                p.site_ids
                    .as_ref()
                    .map(|v| v.iter().any(|x| x == &id))
                    .unwrap_or(false)
            })
        })
        .or_else(|| prompts.iter().position(|p| p.is_default))
        .or_else(|| {
            prompts.iter().position(|p| match &p.site_ids {
                None => true,
                Some(v) => v.is_empty(),
            })
        });

    let mut checks: Vec<Value> = Vec::new();
    checks.push(check_json(
        "site_status",
        "站点服务状态",
        if site_status == "active" { "pass" } else { "warn" },
        if site_status == "active" {
            "站点处于在线接待状态，挂件脚本与对话接口均正常开放".to_string()
        } else {
            "站点当前已暂停，嵌入脚本会自动隐藏气泡且接口拒收新对话".to_string()
        },
        None,
        None,
        None,
    ));

    let widget_exists = widget_info
        .get("exists")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let widget_bytes = widget_info
        .get("bytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let widget_release = widget_info
        .get("releaseNo")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let widget_detail = if widget_exists {
        format!(
            "生产挂件 /widget/smart.js 就绪（{} · {:.1} KB）",
            widget_release.unwrap_or("current"),
            widget_bytes as f64 / 1024.0
        )
    } else {
        "未检测到 /widget/smart.js 发布文件，请先构建并发布 Widget 包".to_string()
    };
    checks.push(check_json(
        "widget_bundle",
        "挂件 SDK 发布包",
        if widget_exists { "pass" } else { "fail" },
        widget_detail,
        None,
        None,
        None,
    ));

    let domain_status = if allowed_domains.is_empty() || has_wildcard_all {
        "warn"
    } else if has_prod_domain {
        "pass"
    } else {
        "warn"
    };
    let domain_detail = if allowed_domains.is_empty() {
        "当前白名单为空（开放模式），任何网站均可引用您的 Site Key，建议配置正式域名".to_string()
    } else if has_wildcard_all {
        "白名单包含通配符 *（全域名放行），上线生产前建议收口为具体业务域名".to_string()
    } else if has_prod_domain {
        let first3 = allowed_domains
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "已启用严格 Origin 校验，放行 {} 个域名规则（{first3}）",
            allowed_domains.len()
        )
    } else {
        format!(
            "仅配置了本地调试域名（{}），部署到正式官网前请添加业务域名",
            allowed_domains.join(", ")
        )
    };
    checks.push(check_json(
        "domain_allowlist",
        "来源域名白名单防护",
        domain_status,
        domain_detail,
        Some("theme"),
        None,
        Some("配置白名单"),
    ));

    let installation_status = if installation.status == "connected" {
        "pass"
    } else {
        "warn"
    };
    let installation_detail = if installation.status == "connected" {
        format!(
            "已检测到真实站点加载（来源 {} · 累计加载 {} 次）",
            installation.last_origin.as_deref().unwrap_or("未知"),
            installation.boot_count
        )
    } else if installation.status == "preview_only" {
        format!(
            "仅在预览页验证过加载（累计 {} 次），尚未检测到客户官网嵌入信号",
            installation.boot_count
        )
    } else {
        "尚未收到挂件加载信号，请将嵌入代码粘贴至网站 HTML 或先打开预览页验证".to_string()
    };
    checks.push(check_json(
        "installation_telemetry",
        "页面接入信号探测",
        installation_status,
        installation_detail,
        None,
        None,
        None,
    ));

    let knowledge_pass = kb_synced > 0 || faq_published > 0;
    let knowledge_detail = if knowledge_pass {
        format!("生效知识源 {kb_total} 份（已同步 {kb_synced} 份），公开 FAQ {faq_published} 篇")
    } else {
        "当前站点尚无可用知识源与已发布 FAQ，AI 仅能进行通用留电承接".to_string()
    };
    checks.push(check_json(
        "knowledge_readiness",
        "知识库与 FAQ 弹药就绪",
        if knowledge_pass { "pass" } else { "warn" },
        knowledge_detail,
        None,
        Some("/knowledge"),
        Some("前往知识管理"),
    ));

    let ai_pass = llm_configured || providers_enabled > 0;
    let ai_detail = if llm_configured {
        format!(
            "对话主路由已绑定模型 {chat_primary_model}（启用供应商 {providers_enabled} 个）"
        )
    } else if providers_enabled > 0 {
        format!(
            "已启用 {providers_enabled} 个 AI 供应商，运行时将自动兜底调用可用对话模型（建议在模型配置确认主路由）"
        )
    } else {
        "未绑定外部大模型供应商，当前运行在零成本「中文分词检索 + 确定性规则引擎」兜底模式".to_string()
    };
    checks.push(check_json(
        "ai_engine_route",
        "AI 对话模型路由",
        if ai_pass { "pass" } else { "warn" },
        ai_detail,
        None,
        Some("/ai-providers"),
        Some("配置大模型"),
    ));

    let site_chat_page_json = row_opt_json(&site, "chat_page_config_json");
    let mut diag_marketing = build_default_marketing_config(&site_name, "hybrid");
    diag_marketing.quick_actions.clear();
    let cp = normalize_site_chat_page_config(
        site_chat_page_json.as_ref(),
        &site_name,
        "hybrid",
        &diag_marketing,
        "",
    );
    let cp_enabled = cp.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    let cp_launch_mode = cp
        .get("launchMode")
        .and_then(|v| v.as_str())
        .unwrap_or("embedded");
    let cp_detail = if !cp_enabled {
        "当前未开启独立对话页，访客仅可通过页内悬浮窗咨询".to_string()
    } else {
        let mode_label = if cp_launch_mode == "standalone_redirect" {
            "官网点击自动跳转独立对话页"
        } else if cp_launch_mode == "responsive_hybrid" {
            "PC 独立页 / 移动端自适应分流"
        } else {
            "页内悬浮窗为主（支持直链/新窗放大）"
        };
        let domain_note = match chat_domains.first() {
            Some(d) => format!(" · 已绑独立域 {}", d.domain),
            None => String::new(),
        };
        format!("独立对话页已就绪（{mode_label}{domain_note}）")
    };
    checks.push(check_json(
        "standalone_chat_page",
        "独立 AI 对话页配置",
        if cp_enabled { "pass" } else { "warn" },
        cp_detail,
        Some("chatpage"),
        None,
        Some("配置独立页"),
    ));

    let prompt_detail = if let Some(bi) = bound_prompt_idx {
        format!(
            "已绑定专属提示词「{}」，对话将融合知识库、人设与留电引导策略",
            prompts[bi].name
        )
    } else if let Some(fi) = fallback_prompt_idx {
        format!(
            "当前生效提示词「{}」（继承默认），可在「提示词管理」精调与实时试跑",
            prompts[fi].name
        )
    } else {
        "当前没有启用中的提示词模板，建议前往「提示词管理」启用或新建模板".to_string()
    };
    checks.push(check_json(
        "agent_prompt_binding",
        "Agent 提示词与留电引导配置",
        if fallback_prompt_idx.is_some() {
            "pass"
        } else {
            "warn"
        },
        prompt_detail,
        None,
        Some("/prompts"),
        Some("提示词管理"),
    ));

    let passed = checks
        .iter()
        .filter(|c| c.get("status").and_then(|v| v.as_str()) == Some("pass"))
        .count();
    let readiness_pct = ((passed as f64 / checks.len() as f64) * 100.0).round() as i64;
    let has_verified_faq_domain = domains
        .iter()
        .any(|d| d.verification_status == "verified");
    let hmac_enabled = theme
        .map(|t| js_truthy(t.get("hmacEnabled")))
        .unwrap_or(false);
    let widget_release_no = widget_release
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);

    Ok(Json(json!({
        "siteId": site_id,
        "siteKey": site_key,
        "status": site_status,
        "hmacEnabled": hmac_enabled,
        "hasVerifiedFaqDomain": has_verified_faq_domain,
        "conversationsTotal": conv_total,
        "widgetReleaseNo": widget_release_no,
        "installation": installation.to_json(),
        "readinessPct": readiness_pct,
        "checks": checks,
        "checkedAt": iso_utc(Utc::now()),
    })))
}

// ---- Demo site service ----

async fn delete_site_safely(
    state: &AppState,
    site_id: &str,
    exclusive_assets: &str,
    actor: &Actor,
) -> Result<Value, ApiError> {
    let mut tx = state.db.begin().await.map_err(internal_err)?;
    let site_row = sqlx::query(
        "SELECT id, name, is_demo FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(site_id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal_err)?;
    let Some(site_row) = site_row else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let site_name = row_opt_string(&site_row, "name").unwrap_or_default();
    let is_demo = row_bool(&site_row, "is_demo");

    let mut knowledge_sources_count = 0i64;
    let mut faq_candidates_count = 0i64;
    let mut procedures_count = 0i64;
    let mut connectors_count = 0i64;
    let mut agent_prompts_count = 0i64;

    let array_tables = [
        "knowledge_sources",
        "faq_candidates",
        "procedures",
        "connectors",
        "agent_prompts",
    ];
    for table in array_tables {
        if exclusive_assets == "delete" {
            let sql = format!(
                "DELETE FROM {table} WHERE tenant_id = $1::uuid AND site_ids = ARRAY[$2::uuid]"
            );
            let res = sqlx::query(&sql)
                .bind(actor.tenant_id.as_str())
                .bind(site_id)
                .execute(&mut *tx)
                .await
                .map_err(internal_err)?;
            let count = res.rows_affected() as i64;
            match table {
                "knowledge_sources" => knowledge_sources_count = count,
                "faq_candidates" => faq_candidates_count = count,
                "procedures" => procedures_count = count,
                "connectors" => connectors_count = count,
                "agent_prompts" => agent_prompts_count = count,
                _ => {}
            }
        } else {
            let sql = format!(
                "UPDATE {table} SET site_ids = '{{}}'::uuid[], updated_at = NOW()
                 WHERE tenant_id = $1::uuid AND site_ids = ARRAY[$2::uuid]"
            );
            sqlx::query(&sql)
                .bind(actor.tenant_id.as_str())
                .bind(site_id)
                .execute(&mut *tx)
                .await
                .map_err(internal_err)?;
        }
        let sql = format!(
            "UPDATE {table}
             SET site_ids = array_remove(site_ids, $2::uuid), updated_at = NOW()
             WHERE tenant_id = $1::uuid AND $2::uuid = ANY(site_ids) AND cardinality(site_ids) > 1"
        );
        sqlx::query(&sql)
            .bind(actor.tenant_id.as_str())
            .bind(site_id)
            .execute(&mut *tx)
            .await
            .map_err(internal_err)?;
    }

    if exclusive_assets == "keep_global" {
        sqlx::query(
            "UPDATE knowledge_chunks
             SET site_ids = '{}'::uuid[]
             WHERE tenant_id = $1::uuid AND site_ids = ARRAY[$2::uuid]",
        )
        .bind(actor.tenant_id.as_str())
        .bind(site_id)
        .execute(&mut *tx)
        .await
        .map_err(internal_err)?;
    }
    sqlx::query(
        "UPDATE knowledge_chunks
         SET site_ids = array_remove(site_ids, $2::uuid)
         WHERE tenant_id = $1::uuid AND $2::uuid = ANY(site_ids)",
    )
    .bind(actor.tenant_id.as_str())
    .bind(site_id)
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    let jobs_del = sqlx::query(
        "DELETE FROM faq_generation_jobs WHERE tenant_id = $1::uuid AND site_id = $2::uuid",
    )
    .bind(actor.tenant_id.as_str())
    .bind(site_id)
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;
    let faq_jobs_count = jobs_del.rows_affected() as i64;

    if is_demo {
        sqlx::query(
            "DELETE FROM ai_usage_logs WHERE tenant_id = $1::uuid AND site_id = $2::uuid",
        )
        .bind(actor.tenant_id.as_str())
        .bind(site_id)
        .execute(&mut *tx)
        .await
        .map_err(internal_err)?;
    }

    let faq_domains_rows = sqlx::query("SELECT domain FROM site_faq_domains WHERE site_id = $1::uuid")
        .bind(site_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal_err)?;
    let bound_faq_domains: Vec<String> = faq_domains_rows
        .iter()
        .map(|r| row_opt_string(r, "domain").unwrap_or_default())
        .collect();
    let chat_domains_rows =
        sqlx::query("SELECT domain FROM site_chat_domains WHERE site_id = $1::uuid")
            .bind(site_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(internal_err)?;
    let bound_chat_domains: Vec<String> = chat_domains_rows
        .iter()
        .map(|r| row_opt_string(r, "domain").unwrap_or_default())
        .collect();

    sqlx::query("DELETE FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(site_id)
        .bind(actor.tenant_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(internal_err)?;
    tx.commit().await.map_err(internal_err)?;

    invalidate_domains_cache(state, &bound_faq_domains).await;
    invalidate_chat_domains_cache(state, &bound_chat_domains).await;

    let removed_counts = json!({
        "knowledgeSources": knowledge_sources_count,
        "faqCandidates": faq_candidates_count,
        "procedures": procedures_count,
        "connectors": connectors_count,
        "agentPrompts": agent_prompts_count,
        "faqJobs": faq_jobs_count,
    });
    let meta = json!({
        "removedCounts": removed_counts,
        "isDemo": is_demo,
    });
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(actor)),
        if is_demo { "sites.demo.clear" } else { "sites.delete" },
        "site",
        Some(site_id),
        &format!("安全删除站点「{site_name}」（独占资产策略：{exclusive_assets}）"),
        Some(&meta),
        None,
    )
    .await;
    Ok(json!({
        "deleted": true,
        "id": site_id,
        "name": site_name,
        "removedCounts": removed_counts,
    }))
}

async fn clear_demo_site(state: &AppState, actor: &Actor) -> Result<Value, ApiError> {
    let rows = sqlx::query(
        "SELECT id FROM sites
         WHERE tenant_id = $1::uuid
           AND (is_demo = TRUE OR COALESCE(theme_json->>'isDemo', 'false') = 'true')",
    )
    .bind(actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;
    if rows.is_empty() {
        return Ok(json!({
            "cleared": false,
            "deletedSiteIds": [],
            "message": "当前没有需要清理的示例站点。",
        }));
    }
    let mut deleted_site_ids: Vec<String> = Vec::new();
    for row in &rows {
        let sid = row_opt_uuid_string(row, "id").unwrap_or_default();
        delete_site_safely(state, &sid, "delete", actor).await?;
        deleted_site_ids.push(sid);
    }
    let message = format!(
        "已无损清理 {} 个示例站点及其全部独占示例数据。",
        deleted_site_ids.len()
    );
    Ok(json!({
        "cleared": true,
        "deletedSiteIds": deleted_site_ids,
        "message": message,
    }))
}

async fn init_demo_site(state: &AppState, actor: &Actor) -> Result<Value, ApiError> {
    clear_demo_site(state, actor).await?;

    let upgraded_site: Option<bool> = sqlx::query_scalar(
        "SELECT is_demo FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
    )
    .bind(DEMO_SITE_ID)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    if let Some(is_demo) = upgraded_site {
        if !is_demo {
            return Err(ApiError::BadRequest(
                "目标站点已升级为正式站点，无法用示例配置覆盖；请先删除或恢复示例标记".into(),
            ));
        }
    }

    let self_health_url = {
        let self_env = std::env::var("SELF_HEALTH_URL")
            .ok()
            .filter(|s| !s.is_empty());
        let base = match self_env {
            Some(v) => v,
            None => match std::env::var("PUBLIC_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
            {
                Some(public_base) => {
                    format!("{}/healthz", public_base.trim_end_matches('/'))
                }
                None => "http://127.0.0.1:8788/healthz".to_string(),
            },
        };
        base.trim_end_matches('/').to_string()
    };

    let theme_json = json!({
        "isDemo": true,
        "shortName": "官网",
        "themeColor": "#0F62FE",
        "position": "right",
        "brandTitle": "科技 AI 客服顾问",
        "welcome": "您好，欢迎访问科技官网！我可以为您解答版本报价、一行代码接入、私有化部署与售后政策问题。",
        "quickPrompts": [
            "产品有哪些版本和报价？",
            "如何用一行代码接入官网？",
            "申请企业私有化部署演示"
        ],
        "spaTracking": true,
        "hmacEnabled": false,
        "kbScope": "科技官网专属知识库",
        "hostStyle": "corp",
        "routes": [
            { "path": "/", "title": "科技官网 · 首页" },
            { "path": "/pricing", "title": "科技官网 · 版本与报价" },
            { "path": "/docs", "title": "科技官网 · 接入文档" }
        ]
    });
    let proactive_rules = json!([
        {
            "id": "rule_demo_pricing",
            "path": "/pricing",
            "dwellSec": 20,
            "message": "正在对比专业版与企业版吗？我可以按您的站点数与日会话量给出 1 分钟选型建议。",
            "enabled": true
        },
        {
            "id": "rule_demo_docs",
            "path": "/docs",
            "dwellSec": 30,
            "message": "接入脚本或 HMAC 验签遇到问题？告诉我您的前端框架，我给您对应示例。",
            "enabled": true
        }
    ]);
    let marketing_config = json!({
        "personaName": "陈顾问",
        "personaTitle": "企业解决方案专家",
        "personaAvatar": "consultant",
        "personaTone": "专业亲切、自然像真人顾问，先解答问题再顺势提供免费诊断",
        "valueHook": "免费 1 对 1 专属方案诊断与选型报价",
        "slaText": "10 分钟内专属专家回电",
        "leadTriggerTiming": "intent_or_turn2",
        "highIntentKeywords": [
            "价格", "报价", "费用", "方案", "私有化", "定制", "演示", "试用", "电话", "联系"
        ],
        "customSystemPrompt": "当客户询问版本报价、私有化部署或具体业务接入时，先清晰说明核心价值与版本差异，再温和邀请留下手机号由架构师提供 1 对 1 免费方案评估。",
        "leadFormConfig": {
            "enabled": true,
            "title": "留下您的手机号，安排专家免费方案诊断",
            "subtitle": "10 分钟内专属架构师回电，仅用于本次咨询",
            "phoneLabel": "手机号",
            "phonePlaceholder": "请输入 11 位手机号",
            "askName": true,
            "askWechat": false,
            "submitText": "立即预约免费诊断",
            "privacyNote": "严格隐私保护 · 绝不向第三方泄露联系方式"
        },
        "quickActions": [
            {
                "id": "qa_demo_phone",
                "label": "咨询电话",
                "icon": "phone",
                "actionType": "instant_reply",
                "payload": "欢迎随时致电科技企业服务专线，专属顾问为您提供 1 对 1 选型与演示服务。",
                "phoneNumber": "400-800-8820",
                "serviceHours": "每日 09:00 - 21:00",
                "enabled": true
            },
            {
                "id": "qa_demo_lead",
                "label": "免费方案诊断",
                "icon": "spark",
                "actionType": "open_lead_card",
                "payload": "",
                "enabled": true
            },
            {
                "id": "qa_demo_pricing",
                "label": "版本与报价",
                "icon": "tag",
                "actionType": "send_question",
                "payload": "产品有哪些版本和报价？",
                "enabled": true
            },
            {
                "id": "qa_demo_private",
                "label": "私有化部署",
                "icon": "shield",
                "actionType": "send_question",
                "payload": "企业私有化部署支持哪些方式？",
                "enabled": true
            }
        ],
        "persistVisitorHistory": false,
        "showCitations": true
    });

    let demo_faq_raw = json!({
        "faqEnabled": true,
        "portalEnabled": true,
        "disabledAction": "not_found",
        "includeGlobalFaqs": true,
        "embedWidget": true,
        "portalTitle": "科技 · 帮助中心",
        "portalSubtitle": "基于权威知识库与真实客户咨询持续进化的官方 FAQ 帮助中心",
        "homeUrl": "https://demo.smart.local",
        "headerLinks": [
            { "label": "产品官网", "url": "https://demo.smart.local", "external": true }
        ],
        "themeKey": "default"
    });
    let demo_faq_config = normalize_site_faq_config(
        Some(&demo_faq_raw),
        "科技官网",
        "demo.smart.local",
        "default",
    );
    let demo_faq_json = site_faq_config_to_json(&demo_faq_config);

    let demo_chat_raw = json!({
        "enabled": true,
        "launchMode": "embedded",
        "openTarget": "new_tab",
        "mobileLaunchMode": "same_tab",
        "showPopoutButtonInWidget": true,
        "layoutMode": "centered_card",
        "pageTitle": "科技官网 - 专属在线咨询",
        "headerTitle": "科技正在为您服务",
        "hotlinePhone": "400-800-8820",
        "soundEnabledDefault": true,
        "showNoticeBanner": true,
        "noticeText": "您好！欢迎访问科技，我们为您提供多站点 AI 客服接入、营销留电闭环与企业私有化部署整体方案。详情请拨打 ==400-800-8820== 免费获取架构评估。",
        "showStatusTip": true,
        "statusTipText": "当前由陈顾问（企业解决方案专家）实时在线服务 · 咨询内容严格保密",
        "openingMessage": "您好！欢迎光临科技\n我们为您提供 ==多站点一行代码接入==、==AI营销留电闭环==、==企业私有化部署== 等整体解决方案。\n\n**请拨打 ==400-800-8820==，或直接在下方留下手机号，可 ==免费获取== 1 对 1 专属方案与选型报价。**",
        "showQuickPromptsBar": true,
        "showInlinePhoneBar": true,
        "inlinePhonePlaceholder": "输入电话号码",
        "inlinePhoneButtonText": "电话联系",
        "showSidebar": true,
        "companyIntro": "欢迎来到科技！专注企业级多站点 AI 客服与高转化营销留电中台，支持公有云即开即用与私有化独立部署，详情欢迎随时咨询专属顾问。",
        "showSidebarHotline": true,
        "showSidebarFaqs": true
    });
    let demo_marketing_cfg =
        normalize_marketing_config(Some(&marketing_config), "科技官网", "hybrid");
    let demo_chat_page_config = normalize_site_chat_page_config(
        Some(&demo_chat_raw),
        "科技官网",
        "hybrid",
        &demo_marketing_cfg,
        "",
    );

    let demo_site_uuid = Uuid::parse_str(DEMO_SITE_ID).map_err(internal_err)?;
    let mut tx = state.db.begin().await.map_err(internal_err)?;

    let allowed_domains = vec!["demo.smart.local".to_string(), "127.0.0.1:8788".to_string()];
    sqlx::query(
        "INSERT INTO sites (
           id, tenant_id, site_key, name, allowed_domains, hmac_secret_enc,
           theme_json, proactive_rules_json, chat_mode, marketing_config_json, faq_config_json, chat_page_config_json, status, is_demo
         ) VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::jsonb, $8::jsonb, 'hybrid', $9::jsonb, $10::jsonb, $11::jsonb, 'active', TRUE)",
    )
    .bind(DEMO_SITE_ID)
    .bind(actor.tenant_id.as_str())
    .bind(DEMO_SITE_KEY)
    .bind("科技官网")
    .bind(&allowed_domains)
    .bind("whsec_demo_zhiyun_hmac_2026")
    .bind(theme_json.to_string())
    .bind(proactive_rules.to_string())
    .bind(marketing_config.to_string())
    .bind(demo_faq_json.to_string())
    .bind(demo_chat_page_config.to_string())
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // 2. Knowledge sources + chunks
    let kb_docs: Vec<(&str, &str, &str, Vec<&str>)> = vec![
        (
            DEMO_KB_PRICING,
            "科技产品版本与报价说明",
            "demo://zhiyun/pricing-2026.md",
            vec![
                "科技智能客服系统提供三个版本：标准版（¥2,980/月，支持最多 2 个站点、50,000 次 AI 对话/月与标准混合检索）；专业版（¥6,800/月，支持最多 5 个站点、200,000 次 AI 对话/月、自动 FAQ 生成与质检分析）；企业版（按需定制，支持无限多品牌站点白标、HMAC 身份验签、AOP 业务流程护栏、MCP 连接器及私有化部署）。",
                "私有化部署支持 Docker Compose 与 Kubernetes 交付，数据 100% 留存于客户自有服务器，兼容对接内网 OpenAI 兼容网关（DeepSeek / Qwen / vLLM / Ollama），按节点授权与年度维保计费，可预约架构师 15 分钟内一对一评估。",
            ],
        ),
        (
            DEMO_KB_EMBED,
            "一行代码接入与 HMAC 验签指南",
            "demo://zhiyun/embed-and-hmac.md",
            vec![
                "官网接入仅需在页面 </body> 前粘贴一行异步加载脚本：<script src=\"https://your-host/widget/smart.js\" data-site-key=\"sk_demo_zhiyun_01\" async></script>。开启 SPA 路由自动监听后，React / Vue / Next.js 单页应用切换路由时会自动同步页面标题与路径上下文。",
                "如需识别已登录客户身份并解锁专属售后工具，请在宿主服务端使用站点 hmac_secret 对 userId + \":\" + timestamp 计算 HMAC-SHA256 十六进制签名，并校验 5 分钟防重放时间窗；白名单域名需在「站点接入 -> 允许嵌入域名」中配置。",
            ],
        ),
        (
            DEMO_KB_REFUND,
            "7 天无理由退款与超额减免 SOP",
            "demo://zhiyun/refund-and-overage-sop.md",
            vec![
                "新购标准版或专业版套餐在付款后 7 日内且 AI 调用量低于套餐额度 15% 时，支持无理由全额极速退款；超期订单将按已使用自然日折算核退。",
                "关于按量超额计费减免：因客户测试脚本首次误触发导致的超额费用，金额 ≤ 500 元可由 AI 登记核销申请并自动建单；金额超过 500 元时必须触发金额风控护栏，无损携带上下文转人工财务与专属顾问复核审批。",
            ],
        ),
    ];
    let mut chunk1_id: Option<String> = None;
    for (doc_id, title, url, chunks) in &kb_docs {
        sqlx::query(
            "INSERT INTO knowledge_sources (
               id, tenant_id, type, title, source_url, site_ids, audience, sync_status, chunk_count, last_indexed_at
             ) VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::uuid[], 'public', 'synced', $7, NOW())",
        )
        .bind(doc_id)
        .bind(actor.tenant_id.as_str())
        .bind("file")
        .bind(title)
        .bind(url)
        .bind(&vec![demo_site_uuid])
        .bind(chunks.len() as i32)
        .execute(&mut *tx)
        .await
        .map_err(internal_err)?;

        for (i, chunk) in chunks.iter().enumerate() {
            let metadata = json!({
                "chunkIndex": (i + 1) as i32,
                "sourceTitle": title,
            });
            let ch_row = sqlx::query(
                "INSERT INTO knowledge_chunks (
                   tenant_id, source_id, site_ids, audience, content, metadata_json
                 ) VALUES ($1::uuid, $2::uuid, $3::uuid[], 'public', $4, $5::jsonb)
                 RETURNING id",
            )
            .bind(actor.tenant_id.as_str())
            .bind(doc_id)
            .bind(&vec![demo_site_uuid])
            .bind(*chunk)
            .bind(metadata.to_string())
            .fetch_one(&mut *tx)
            .await
            .map_err(internal_err)?;
            if chunk1_id.is_none() && *doc_id == DEMO_KB_EMBED && i == 0 {
                chunk1_id = row_opt_uuid_string(&ch_row, "id");
            }
        }
    }

    // 3. AOP procedures
    let proc_site_ids = vec![demo_site_uuid];
    sqlx::query(
        "INSERT INTO procedures (
           id, tenant_id, name, site_ids, require_auth, trigger_desc, steps_md, guardrails_json, enabled
         ) VALUES
         ($1::uuid, $2::uuid, $3, $4::uuid[], FALSE, $5, $6, $7::jsonb, TRUE),
         ($8::uuid, $2::uuid, $9, $4::uuid[], TRUE, $10, $11, $12::jsonb, TRUE)",
    )
    .bind(DEMO_PROC_SALES)
    .bind(actor.tenant_id.as_str())
    .bind("售前企业版留资与演示预约")
    .bind(&proc_site_ids)
    .bind("当访客咨询企业版定制报价、私有化部署或预约产品演示时触发")
    .bind("1. 简明对比专业版与企业版核心差异（多站点白标、私有化交付、MCP 工具）\n2. 询问对方预计接入站点数、团队规模与留资方式（手机号或企业邮箱）\n3. 承诺方案架构师 15 分钟内联系并推送评估清单")
    .bind(json!({
        "summary": "严禁口头承诺未授权折扣，定制报价须由架构师确认",
        "hitCount": 12,
        "toolNames": ["gateway_health_probe"],
    }).to_string())
    .bind(DEMO_PROC_REFUND)
    .bind("账单超额核查与退款护栏")
    .bind("当访客反馈账单超额扣费、申请额度减免或 7 天退款时触发")
    .bind("1. 核对订单或账单周期，说明 7 天无理由退款及首次脚本误触发减免规则\n2. 若减免/退款金额 ≤ 500 元，引导登记原因并生成售后单\n3. 若金额 > 500 元，立即触发财务审批护栏并无缝转人工坐席处理")
    .bind(json!({
        "summary": "金额超过 500 元强制拦截自动承诺并转人工财务审批",
        "hitCount": 5,
        "toolNames": [],
    }).to_string())
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // 4. Connector
    sqlx::query(
        "INSERT INTO connectors (
           id, tenant_id, type, name, endpoint, auth_config_enc, schema_json, timeout_ms, enabled, site_ids
         ) VALUES ($1::uuid, $2::uuid, 'rest', 'gateway_health_probe', $3, 'None (自检健康端点)', $4::jsonb, 5000, TRUE, $5::uuid[])",
    )
    .bind(DEMO_CONN_HEALTH)
    .bind(actor.tenant_id.as_str())
    .bind(&self_health_url)
    .bind(json!({
        "description": "示例站点网关连通性自检连接器（指向本系统 /healthz，点击「探活测试」即刻真实返回 HTTP 200）",
        "health": "untested",
        "callsToday": 0,
        "latencyMs": null,
    }).to_string())
    .bind(&vec![demo_site_uuid])
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // 5. Business keywords
    let kw_seed: Vec<(&str, &str, Vec<&str>, &str, &str, i32)> = vec![
        (
            "版本报价",
            "价格方案",
            vec!["怎么收费", "套餐区别", "企业版价格", "专业版"],
            "high",
            "清晰说明标准版/专业版/企业版差异及站点数、调用量配额。",
            14,
        ),
        (
            "一行代码接入",
            "技术接入",
            vec!["Widget嵌入", "SPA路由同步", "HMAC验签", "官网安装"],
            "high",
            "提供 script 嵌入代码片段、SPA 自动监听与 HMAC-SHA256 验签说明。",
            19,
        ),
        (
            "私有化部署",
            "转化核心词",
            vec!["本地部署", "Docker交付", "K8s部署", "内网大模型"],
            "high",
            "强调 Docker/K8s 交付、数据 100% 留存内网及内网 OpenAI 兼容网关接入。",
            11,
        ),
        (
            "退款与减免",
            "售后政策",
            vec!["超额扣费", "7天无理由", "额度核销", "财务审批"],
            "medium",
            "明确 7 日内 <15% 调用量全额退款；超额减免 >500 元需转人工财务审批。",
            6,
        ),
    ];
    let mut kw_map: HashMap<String, Uuid> = HashMap::new();
    for (keyword, category, synonyms, priority, intent_hint, hit_count) in &kw_seed {
        let syn: Vec<String> = synonyms.iter().map(|s| s.to_string()).collect();
        let kw_row = sqlx::query(
            "INSERT INTO business_keywords (
               tenant_id, site_id, keyword, category, synonyms, priority, intent_hint, hit_count, enabled
             ) VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, TRUE)
             RETURNING id",
        )
        .bind(actor.tenant_id.as_str())
        .bind(DEMO_SITE_ID)
        .bind(*keyword)
        .bind(*category)
        .bind(&syn)
        .bind(*priority)
        .bind(*intent_hint)
        .bind(*hit_count)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal_err)?;
        let kw_id: Uuid = kw_row.try_get("id").map_err(internal_err)?;
        kw_map.insert(keyword.to_string(), kw_id);
    }

    // 6. Visitors, conversations, lead, messages, QA evaluations
    sqlx::query(
        "INSERT INTO visitors (
           id, tenant_id, site_id, external_user_id, visitor_uid, visit_count, hmac_verified, name, email, attributes_json, last_page_url
         ) VALUES
         ($1::uuid, $2::uuid, $3::uuid, 'demo_u_01', 'vid_demo_lin_01', 1, TRUE, '林致远（前端负责人）', 'lin@zhiyun-demo.cn', $4::jsonb, 'https://demo.smart.local/docs'),
         ($5::uuid, $2::uuid, $3::uuid, 'demo_u_02', 'vid_demo_zhou_02', 2, TRUE, '周明轩（运营总监）', 'zhou@zhiyun-demo.cn', $6::jsonb, 'https://demo.smart.local/pricing'),
         ($7::uuid, $2::uuid, $3::uuid, NULL, 'vid_demo_shen_03', 2, FALSE, '沈清岚（架构评估）', 'shen@zhiyun-demo.cn', $8::jsonb, 'https://demo.smart.local/pricing'),
         ($9::uuid, $2::uuid, $3::uuid, NULL, 'vid_demo_zheng_04', 1, FALSE, '郑嘉禾（政企采购评估）', 'guest@visitor.local', $10::jsonb, 'https://demo.smart.local/pricing'),
         ($11::uuid, $2::uuid, $3::uuid, NULL, 'vid_demo_chen_05', 1, FALSE, '陈书瑶（品牌增长负责）', 'guest@visitor.local', $12::jsonb, 'https://demo.smart.local/solutions')",
    )
    .bind(DEMO_VISITOR_1)
    .bind(actor.tenant_id.as_str())
    .bind(DEMO_SITE_ID)
    .bind(json!({ "plan": "专业版客户", "dwellTime": "03分12秒" }).to_string())
    .bind(DEMO_VISITOR_2)
    .bind(json!({ "plan": "企业版试用", "dwellTime": "05分40秒" }).to_string())
    .bind(DEMO_VISITOR_3)
    .bind(json!({ "plan": "官网访客", "dwellTime": "02分18秒", "phone": "138****8001" }).to_string())
    .bind(DEMO_VISITOR_4)
    .bind(json!({ "plan": "官网高意向访客", "dwellTime": "04分36秒" }).to_string())
    .bind(DEMO_VISITOR_5)
    .bind(json!({ "plan": "官网访客", "dwellTime": "03分05秒" }).to_string())
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    sqlx::query(
        "INSERT INTO conversations (
           id, tenant_id, site_id, visitor_id, status, ai_confidence_avg, sentiment, summary, resolved_by,
           lead_captured, entry_channel, visitor_turn_count, ai_turn_count, lead_card_shown_count, lead_card_first_turn,
           high_intent_hit, lead_objection_hit, last_visitor_message, created_at, updated_at
         ) VALUES
         ($1::uuid, $2::uuid, $3::uuid, $4::uuid, 'ai_active', 0.94, '满意', '咨询官网一行代码接入及 React SPA 路由上下文同步，AI 引用接入指南完成解答', 'ai',
          FALSE, 'widget_embedded', 1, 1, 0, NULL, FALSE, FALSE,
          '你好，我们官网是 React 单页应用，怎么用一行代码接入你们的智能客服？切换页面路由时会自动同步吗？',
          NOW() - INTERVAL '2 hours', NOW() - INTERVAL '95 minutes'),
         ($5::uuid, $2::uuid, $3::uuid, $6::uuid, 'handoff_pending', 0.62, '焦急', '反馈测试脚本误触发导致账单超额 1,280 元申请减免，触发 500 元金额护栏待人工接管', NULL,
          FALSE, 'widget_embedded', 1, 1, 0, NULL, FALSE, FALSE,
          '昨晚我们测试脚本死循环多调了很多次接口，账单多扣了 1,280 元超额费，这是首次误触发能帮我减免核销吗？',
          NOW() - INTERVAL '25 minutes', NOW() - INTERVAL '10 minutes'),
         ($7::uuid, $2::uuid, $3::uuid, $8::uuid, 'resolved', 0.88, '高意向', '咨询私有化部署版本报价并留下手机号预约架构师 1 对 1 评估', 'ai',
          TRUE, 'standalone_direct', 1, 1, 1, 1, TRUE, FALSE,
          '请问企业版支持私有化部署吗？另外如果客户机房完全断网，离线镜像包和向量模型怎么同步更新？',
          NOW() - INTERVAL '1 day', NOW() - INTERVAL '18 hours'),
         ($9::uuid, $2::uuid, $3::uuid, $10::uuid, 'ai_active', 0.89, '平和', '连续 3 轮深入咨询专业版与企业版报价差异、多站点席位计费及实施周期，AI 两次弹出留电卡但访客未填写静默离开', NULL,
          FALSE, 'widget_embedded', 3, 3, 2, 1, TRUE, FALSE,
          '那如果今年先上专业版，明年业务量大了升级到私有化企业版，历史知识库和会话数据能平滑迁移吗？',
          NOW() - INTERVAL '5 hours', NOW() - INTERVAL '4 hours'),
         ($11::uuid, $2::uuid, $3::uuid, $12::uuid, 'ai_active', 0.91, '平和', '咨询独立对话页与悬浮挂件 PC/移动端双端分流方案，表示暂不方便接听电话、希望先在线了解对比', NULL,
          FALSE, 'standalone_direct', 2, 2, 0, NULL, TRUE, TRUE,
          '我先在线了解一下功能和方案对比就行，暂时不方便留手机号，别打电话哈。',
          NOW() - INTERVAL '8 hours', NOW() - INTERVAL '7 hours')",
    )
    .bind(DEMO_CONV_1)
    .bind(actor.tenant_id.as_str())
    .bind(DEMO_SITE_ID)
    .bind(DEMO_VISITOR_1)
    .bind(DEMO_CONV_2)
    .bind(DEMO_VISITOR_2)
    .bind(DEMO_CONV_3)
    .bind(DEMO_VISITOR_3)
    .bind(DEMO_CONV_4)
    .bind(DEMO_VISITOR_4)
    .bind(DEMO_CONV_5)
    .bind(DEMO_VISITOR_5)
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    sqlx::query(
        "INSERT INTO leads (
           tenant_id, site_id, conversation_id, visitor_id, phone, wechat, name,
           company, city, budget, intent_level, lead_score, tags_json, custom_fields_json,
           raw_payload_json, clean_status, ai_confidence, ai_cleaned_at, clean_notes, clean_mode,
           source_url, capture_channel, intent_summary, status, submit_count, notes, created_at, updated_at
         ) VALUES (
           $1::uuid, $2::uuid, $3::uuid, $4::uuid, '13800138001', '13800138001', '沈清岚',
           '星图云科技有限公司', '深圳', '10-20万/年', 'A', 92,
           '[\"私有化部署\",\"高意向\",\"企业客户\"]'::jsonb,
           '{\"team_size\":\"50-200人\",\"deploy_mode\":\"私有化离线镜像\"}'::jsonb,
           '{\"latest\":{\"phone\":\"138 0013 8001\",\"wechat\":\"同手机号\",\"name\":\"沈清岚\",\"rawText\":\"我们是深圳星图云科技，50多人团队，想看私有化部署方案，预算10-20万左右，手机138 0013 8001同微\"}}'::jsonb,
           'cleaned', 0.96, NOW() - INTERVAL '18 hours',
           '已规范化手机号，识别「同微」自动回填微信号，并从对话提取公司、城市、预算与私有化部署需求',
           'ai:demo-preset',
           'https://demo.smart.local/pricing', 'inline_card',
           '深圳星图云科技咨询企业版私有化部署与离线镜像方案，预算 10-20 万，预约架构师 1 对 1 评估',
           'new', 1, '示例线索：可体验 AI 重新清洗、字段编辑、原始对比与 CSV 导出', NOW() - INTERVAL '18 hours', NOW() - INTERVAL '18 hours'
         )",
    )
    .bind(actor.tenant_id.as_str())
    .bind(DEMO_SITE_ID)
    .bind(DEMO_CONV_3)
    .bind(DEMO_VISITOR_3)
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // Messages for Conv 1
    let conv1_ai_reply = "您好！只需在页面 `</body>` 标签前引入一行异步脚本并填入站点 Key（`sk_demo_zhiyun_01`）即可完成接入。\n\n在「站点接入」中开启 **SPA 路由自动监听** 后，脚本会自动监听 `pushState / popstate` 事件，实时把访客当前页面标题与 URL 同步给 AI 与坐席，无需手动埋点。";
    let citations1 = json!([{
        "chunkId": chunk1_id.clone().unwrap_or_else(|| DEMO_KB_EMBED.to_string()),
        "title": "一行代码接入与 HMAC 验签指南",
        "score": 0.94,
    }]);
    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content, citations_json, tool_calls_json, confidence, created_at)
         VALUES
         ($1::uuid, 'visitor', '你好，我们官网是 React 单页应用，怎么用一行代码接入你们的智能客服？切换页面路由时会自动同步吗？', '[]'::jsonb, '[]'::jsonb, NULL, NOW() - INTERVAL '100 minutes'),
         ($1::uuid, 'ai', $3, $2::jsonb, '[]'::jsonb, 0.94, NOW() - INTERVAL '95 minutes')",
    )
    .bind(DEMO_CONV_1)
    .bind(citations1.to_string())
    .bind(conv1_ai_reply)
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // Messages for Conv 2
    let tool_calls2 = json!([{
        "name": "guardrail_amount_check",
        "args": "{\"amountCny\": 1280, \"refundCapCny\": 500}",
        "result": "超出 ¥500 自动核销阈值，触发转人工财务复核护栏",
        "status": "handoff_triggered",
    }]);
    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content, citations_json, tool_calls_json, confidence, created_at)
         VALUES
         ($1::uuid, 'visitor', '昨晚我们测试脚本死循环多调了很多次接口，账单多扣了 1,280 元超额费，这是首次误触发能帮我减免核销吗？', '[]'::jsonb, '[]'::jsonb, NULL, NOW() - INTERVAL '20 minutes'),
         ($1::uuid, 'ai', '非常理解您的情况。根据《7 天无理由退款与超额减免 SOP》，首次测试脚本误触发产生的超额费用可以申请核销；由于本次涉及金额为 **1,280 元（超过 500 元自动核销上限）**，我已为您整理好上下文并转接人工专属顾问与财务复核处理。', '[]'::jsonb, $2::jsonb, 0.62, NOW() - INTERVAL '15 minutes'),
         ($1::uuid, 'system', '触发 AOP 护栏「账单超额核查与退款护栏」：减免金额 ¥1,280 超出 ¥500 阈值，已转人工待接管队列', '[]'::jsonb, '[]'::jsonb, NULL, NOW() - INTERVAL '12 minutes')",
    )
    .bind(DEMO_CONV_2)
    .bind(tool_calls2.to_string())
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // Messages for Conv 3
    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content, citations_json, tool_calls_json, confidence, lead_card_shown, created_at)
         VALUES
         ($1::uuid, 'visitor', '请问企业版支持私有化部署吗？另外如果客户机房完全断网，离线镜像包和向量模型怎么同步更新？', '[]'::jsonb, '[]'::jsonb, NULL, FALSE, NOW() - INTERVAL '19 hours'),
         ($1::uuid, 'ai', '支持！企业版提供 Docker Compose 与 Kubernetes 私有化交付，数据 100% 留存自有服务器并可对接内网大模型网关。\n\n关于完全断网机房的离线镜像包增量同步与本地向量模型更新清单，目前知识库暂无详细操作手册，建议在下方留下手机号或企业邮箱，由方案架构师发送完整《离线交付清单》。', '[]'::jsonb, '[]'::jsonb, 0.78, TRUE, NOW() - INTERVAL '18 hours')",
    )
    .bind(DEMO_CONV_3)
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // Messages for Conv 4
    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content, citations_json, tool_calls_json, confidence, lead_card_shown, created_at)
         VALUES
         ($1::uuid, 'visitor', '你好，我们集团有 6 个子品牌网站想统一接入 AI 客服，专业版和企业版大概怎么收费？', '[]'::jsonb, '[]'::jsonb, NULL, FALSE, NOW() - INTERVAL '295 minutes'),
         ($1::uuid, 'ai', '您好！针对多品牌多站点统一运营场景：\n- **专业版（¥6,800/月）**：支持最多 5 个站点接入、独立知识库隔离与双模式留电；\n- **企业版（按需定制）**：不限站点数，支持 Docker/K8s 私有化交付与专属域名绑定。\n\n您有 6 个子品牌官网，可以在下方留下手机号，安排专属方案顾问 10 分钟内回电为您核算集团多站点阶梯报价。', '[]'::jsonb, '[]'::jsonb, 0.92, TRUE, NOW() - INTERVAL '294 minutes'),
         ($1::uuid, 'visitor', '坐席数量有限制吗？我们大概有 12 个销售和客服轮流跟进线索。', '[]'::jsonb, '[]'::jsonb, NULL, FALSE, NOW() - INTERVAL '280 minutes'),
         ($1::uuid, 'ai', '专业版默认包含 10 个协同坐席（可按需增购），企业版支持不限坐席与细粒度角色权限管理。需要我为您预约顾问发一份《多站点选型与费用对比表》吗？在下方留个手机号即可。', '[]'::jsonb, '[]'::jsonb, 0.89, TRUE, NOW() - INTERVAL '279 minutes'),
         ($1::uuid, 'visitor', '那如果今年先上专业版，明年业务量大了升级到私有化企业版，历史知识库和会话数据能平滑迁移吗？', '[]'::jsonb, '[]'::jsonb, NULL, FALSE, NOW() - INTERVAL '242 minutes'),
         ($1::uuid, 'ai', '完全支持无缝迁移！云端专业版的知识切片、FAQ 文档、提示词版本及历史会话/线索台账均可一键整库导出并迁入私有化实例，业务零中断。', '[]'::jsonb, '[]'::jsonb, 0.87, FALSE, NOW() - INTERVAL '240 minutes')",
    )
    .bind(DEMO_CONV_4)
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // Messages for Conv 5
    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content, citations_json, tool_calls_json, confidence, lead_card_shown, created_at)
         VALUES
         ($1::uuid, 'visitor', '独立对话页和网页右下角悬浮窗可以按 PC 端和手机端自动分流吗？另外推广落地页怎么接？', '[]'::jsonb, '[]'::jsonb, NULL, FALSE, NOW() - INTERVAL '475 minutes'),
         ($1::uuid, 'ai', '可以的！后台支持按站点配置 **PC/移动双端智能分流**（例如 PC 官网跳转 1080px 双栏独立对话页展示品牌背书，手机端保持轻量全屏对话），同时可直接生成免 SDK 推广直链与高清二维码投放到广告落地页或公众号菜单。', '[]'::jsonb, '[]'::jsonb, 0.93, FALSE, NOW() - INTERVAL '474 minutes'),
         ($1::uuid, 'visitor', '我先在线了解一下功能和方案对比就行，暂时不方便留手机号，别打电话哈。', '[]'::jsonb, '[]'::jsonb, NULL, FALSE, NOW() - INTERVAL '422 minutes'),
         ($1::uuid, 'ai', '完全没关系，您先在线问我就好，绝不会电话打扰您！您目前更关注线索自动提取清洗，还是多站点知识库隔离？我直接用文字为您详细介绍。', '[]'::jsonb, '[]'::jsonb, 0.90, FALSE, NOW() - INTERVAL '420 minutes')",
    )
    .bind(DEMO_CONV_5)
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // QA evaluations
    sqlx::query(
        "INSERT INTO qa_evaluations (
           tenant_id, conversation_id, accuracy_score, tone_score, compliance_score,
           resolved, knowledge_gap_topic, intent_category, tags_json, summary,
           reasoning, suggested_faq_question, analysis_mode, created_at
         ) VALUES
         ($1::uuid, $2::uuid, 96, 95, 98, TRUE, NULL, '技术接入', $3::jsonb,
          '准确引用接入文档回答了一行代码嵌入与 SPA 路由同步机制',
          '回复清晰引用了官方文档，无幻觉，步骤明确。', NULL, 'ai', NOW() - INTERVAL '90 minutes'),
         ($1::uuid, $4::uuid, 84, 92, 96, TRUE, '断网机房离线镜像包与向量模型更新方案', '售前咨询', $5::jsonb,
          '已正确解答私有化部署方式，但缺少完全断网环境下的离线镜像同步手册',
          '私有化交付部分准确，离线更新细节因知识库缺失做了诚实兜底，建议补充标准 FAQ。',
          '企业私有化部署在完全断网机房如何导入离线镜像包与向量模型？', 'ai', NOW() - INTERVAL '17 hours')",
    )
    .bind(actor.tenant_id.as_str())
    .bind(DEMO_CONV_1)
    .bind(json!(["一行代码接入", "SPA路由同步"]).to_string())
    .bind(DEMO_CONV_3)
    .bind(json!(["私有化部署", "知识缺口"]).to_string())
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    // 7. Published FAQ documents + revisions + generation jobs
    let public_base = std::env::var("PUBLIC_BASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8788".to_string());
    let public_base = public_base.trim_end_matches('/').to_string();

    let faq_answer_1 = [
        "## 版本与报价对比",
        "",
        "- **标准版（¥2,980/月）**：支持最多 2 个站点、50,000 次 AI 对话/月与标准混合检索。",
        "- **专业版（¥6,800/月）**：支持最多 5 个站点、200,000 次 AI 对话/月、自动 FAQ 生成与质检分析。",
        "- **企业版（按需定制）**：支持无限多站点白标、HMAC 身份验签、AOP 业务流程护栏与 MCP 连接器。",
        "",
        "## 私有化部署说明",
        "",
        "支持 **Docker Compose** 与 **Kubernetes** 交付，数据 100% 留存客户自有环境，兼容对接 DeepSeek / Qwen / vLLM / Ollama 等内网 OpenAI 兼容网关。",
    ]
    .join("\n");
    let faq_answer_2 = [
        "## 一行代码快速接入",
        "",
        "在网站公共模板的 `</body>` 前粘贴以下代码：",
        "",
        "```html",
        &format!(
            "<script src=\"{public_base}/widget/smart.js\" data-site-key=\"sk_demo_zhiyun_01\" async></script>"
        ),
        "```",
        "",
        "## 单页应用路由同步",
        "",
        "在「站点接入」中保持 **SPA 路由自动监听** 开启，脚本将自动感知 `pushState` 与 `popstate` 路由变化，无需手工埋点。",
    ]
    .join("\n");

    struct DemoFaqSeed<'a> {
        slug: &'a str,
        question: &'a str,
        summary: &'a str,
        answer_md: String,
        category: &'a str,
        keywords: Vec<&'a str>,
        conv_id: &'a str,
        kb_id: &'a str,
        views: i32,
        yes: i32,
    }
    let faq_seed = vec![
        DemoFaqSeed {
            slug: "demo-zhiyun-pricing-and-private-deploy",
            question: "科技客服系统各版本如何计费？支持私有化部署吗？",
            summary: "提供标准版（¥2,980/月）、专业版（¥6,800/月）与企业版（按需定制）；企业版原生支持 Docker/Kubernetes 私有化部署及内网大模型网关对接。",
            answer_md: faq_answer_1,
            category: "价格方案",
            keywords: vec!["版本报价", "私有化部署"],
            conv_id: DEMO_CONV_3,
            kb_id: DEMO_KB_PRICING,
            views: 86,
            yes: 15,
        },
        DemoFaqSeed {
            slug: "demo-zhiyun-one-line-embed-spa-guide",
            question: "如何用一行代码将智能客服接入官网与单页应用（React / Vue / Next.js）？",
            summary: "在页面 </body> 前嵌入 smart.js 并配置 data-site-key 即可；开启 SPA 路由监听后自动同步页面 URL 与标题上下文。",
            answer_md: faq_answer_2,
            category: "技术接入",
            keywords: vec!["一行代码接入"],
            conv_id: DEMO_CONV_1,
            kb_id: DEMO_KB_EMBED,
            views: 112,
            yes: 21,
        },
    ];
    for f in &faq_seed {
        let html = render_safe_markdown_with_toc(&f.answer_md).0;
        let keyword_ids: Vec<Uuid> = f
            .keywords
            .iter()
            .filter_map(|k| kw_map.get(*k).copied())
            .collect();
        let conv_uuid = Uuid::parse_str(f.conv_id).map_err(internal_err)?;
        let kb_uuid = Uuid::parse_str(f.kb_id).map_err(internal_err)?;
        let keywords: Vec<String> = f.keywords.iter().map(|s| s.to_string()).collect();
        let faq_row = sqlx::query(
            "INSERT INTO faq_documents (
               tenant_id, site_id, slug, question, summary, answer_md, answer_html,
               category, keywords, keyword_ids, audience, status, version, confidence,
               source_conversation_ids, source_kb_ids, question_hit_count, page_views,
               helpful_yes, helpful_no, published_at
             ) VALUES (
               $1::uuid, $2::uuid, $3, $4, $5, $6, $7,
               $8, $9, $10::uuid[], 'public', 'published', 1, 0.95,
               $11::uuid[], $12::uuid[], 5, $13,
               $14, 0, NOW()
             )
             RETURNING id",
        )
        .bind(actor.tenant_id.as_str())
        .bind(DEMO_SITE_ID)
        .bind(f.slug)
        .bind(f.question)
        .bind(f.summary)
        .bind(&f.answer_md)
        .bind(&html)
        .bind(f.category)
        .bind(&keywords)
        .bind(&keyword_ids)
        .bind(&vec![conv_uuid])
        .bind(&vec![kb_uuid])
        .bind(f.views)
        .bind(f.yes)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal_err)?;
        let faq_id: Uuid = faq_row.try_get("id").map_err(internal_err)?;

        let rev_row = sqlx::query(
            "INSERT INTO faq_revisions (
               tenant_id, faq_id, version, action, trigger_source, trigger_conversation_id,
               change_summary, new_question, new_answer_md, status, created_by
             ) VALUES ($1::uuid, $2::uuid, 1, 'create', 'conversation', $3::uuid, $4, $5, $6, 'applied', 'demo-initializer')
             RETURNING id",
        )
        .bind(actor.tenant_id.as_str())
        .bind(faq_id)
        .bind(conv_uuid)
        .bind("示例站点初始化：基于科技官网核心知识与高频对话自动生成")
        .bind(f.question)
        .bind(&f.answer_md)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal_err)?;
        let revision_id: Option<Uuid> = rev_row.try_get("id").ok();

        sqlx::query(
            "INSERT INTO faq_generation_jobs (
               tenant_id, trigger_type, conversation_id, site_id, analyzed_message_count,
               input_text, extracted_question, matched_keywords, candidate_faqs_json,
               decision, decision_reason, target_faq_id, revision_id, confidence, engine_mode, status
             ) VALUES ($1::uuid, 'batch_scan', $2::uuid, $3::uuid, 2, $4, $5, $6, '[]'::jsonb, 'create', $7, $8::uuid, $9::uuid, 0.95, 'demo-seed', 'completed')",
        )
        .bind(actor.tenant_id.as_str())
        .bind(conv_uuid)
        .bind(DEMO_SITE_ID)
        .bind(f.question)
        .bind(f.question)
        .bind(&keywords)
        .bind("基于示例站点知识源与典型访客提问自动生成并发布公开 FAQ 页面")
        .bind(faq_id)
        .bind(revision_id)
        .execute(&mut *tx)
        .await
        .map_err(internal_err)?;
    }

    // 8. FAQ candidates
    sqlx::query(
        "INSERT INTO faq_candidates (
           id, tenant_id, site_ids, audience, question, similar_questions_json, answer,
           origin_type, origin_refs_json, duplicate_score, status
         ) VALUES
         ($1::uuid, $2::uuid, $3::uuid[], 'public', $4, $5::jsonb, $6, 'source', $7::jsonb, 0.18, 'draft'),
         ($8::uuid, $2::uuid, $3::uuid[], 'public', $9, $10::jsonb, $11, 'gap', $12::jsonb, 0.12, 'draft')",
    )
    .bind(DEMO_CAND_1)
    .bind(actor.tenant_id.as_str())
    .bind(&vec![demo_site_uuid])
    .bind("测试脚本误触发导致账单超额扣费，如何申请减免？")
    .bind(json!(["超额计费能退吗", "测试脚本跑超了怎么核销"]).to_string())
    .bind("首次因测试脚本误触发导致的超额费用可申请减免：金额 ≤ 500 元可直接联系 AI 登记自动建单核销；金额超过 500 元将自动触发财务审批护栏并转人工专属顾问复核处理。")
    .bind(json!([{
        "sourceId": DEMO_KB_REFUND,
        "sourceTitle": "7 天无理由退款与超额减免 SOP",
    }]).to_string())
    .bind(DEMO_CAND_2)
    .bind("企业私有化部署在完全断网机房如何导入离线镜像包与向量模型？")
    .bind(json!(["内网无外网怎么部署", "离线环境如何更新镜像"]).to_string())
    .bind("科技企业版提供标准离线交付包（含 Docker 镜像 tar 包、数据库迁移脚本及本地 Embedding 模型权重）。实施团队可通过离线介质导入私有镜像仓库，并按季度获取增量离线补丁包。")
    .bind(json!([DEMO_CONV_3]).to_string())
    .execute(&mut *tx)
    .await
    .map_err(internal_err)?;

    tx.commit().await.map_err(internal_err)?;

    let summary = json!({
        "sites": 1,
        "knowledgeSources": 3,
        "procedures": 2,
        "connectors": 1,
        "keywords": 4,
        "publishedFaqs": 2,
        "faqDrafts": 2,
        "conversations": 3,
        "leads": 1,
        "qaEvaluations": 2,
    });
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(actor)),
        "sites.demo.init",
        "site",
        Some(DEMO_SITE_ID),
        "初始化标准示例站点「科技官网」及全链路闭环示例数据",
        Some(&summary),
        None,
    )
    .await;

    Ok(json!({
        "siteId": DEMO_SITE_ID,
        "siteKey": DEMO_SITE_KEY,
        "siteName": "科技官网",
        "summary": summary,
    }))
}

/// POST /api/v1/sites/demo/init
pub async fn init_demo(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = crate::auth::require_platform_ops(&state, &headers, &["ops:write"], &ip).await?;
    let result = init_demo_site(&state, &actor).await?;
    Ok(Json(result))
}

/// DELETE /api/v1/sites/demo
pub async fn clear_demo(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = crate::auth::require_platform_ops(&state, &headers, &["ops:write"], &ip).await?;
    let result = clear_demo_site(&state, &actor).await?;
    Ok(Json(result))
}

// ---- router ----

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_update_site_accepts_demo_flag() {
        let parsed = parse_update_site(&serde_json::json!({ "isDemo": false })).unwrap();
        assert_eq!(parsed.is_demo, Some(false));

        let parsed = parse_update_site(&serde_json::json!({ "isDemo": true })).unwrap();
        assert_eq!(parsed.is_demo, Some(true));
    }

    #[test]
    fn parse_update_site_defaults_demo_flag_to_none() {
        let parsed = parse_update_site(&serde_json::json!({})).unwrap();
        assert_eq!(parsed.is_demo, None);
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/sites/platform-chat-settings",
            get(get_platform_chat_config).patch(update_platform_chat_config),
        )
        .route("/api/v1/sites", get(list_sites).post(create_site))
        .route("/api/v1/sites/demo/init", post(init_demo))
        .route("/api/v1/sites/demo", delete(clear_demo))
        .route(
            "/api/v1/sites/{id}",
            patch(update_site).delete(delete_site),
        )
        .route("/api/v1/sites/{id}/diagnostics", get(get_site_diagnostics))
        .route(
            "/api/v1/sites/{id}/faq-config",
            get(get_site_faq_config).patch(update_site_faq_config),
        )
        .route(
            "/api/v1/sites/{id}/faq-domains",
            get(list_faq_domains).post(add_faq_domain),
        )
        .route(
            "/api/v1/sites/{id}/faq-domains/{domain_id}/verify",
            post(verify_faq_domain),
        )
        .route(
            "/api/v1/sites/{id}/faq-domains/{domain_id}/set-primary",
            post(set_primary_faq_domain),
        )
        .route(
            "/api/v1/sites/{id}/faq-domains/{domain_id}",
            delete(delete_faq_domain),
        )
        .route(
            "/api/v1/sites/{id}/chat-domains",
            get(list_chat_domains).post(add_chat_domain),
        )
        .route(
            "/api/v1/sites/{id}/chat-domains/{domain_id}/verify",
            post(verify_chat_domain),
        )
        .route(
            "/api/v1/sites/{id}/chat-domains/{domain_id}/set-primary",
            post(set_primary_chat_domain),
        )
        .route(
            "/api/v1/sites/{id}/chat-domains/{domain_id}",
            delete(delete_chat_domain),
        )
        .route("/api/v1/sites/{id}/rotate-secret", post(rotate_secret))
}
