//! Port of apps/api/src/modules/faq-public.controller.ts and the public FAQ
//! JSON/feedback/TLS endpoints from faq-docs.controller.ts.

use crate::error::ApiError;
use crate::tenant::platform_tenant_id;
use crate::faq_portal::{
    bind_params, build_disabled_outcome, evaluate_access, get_platform_settings, is_custom_domain_allowed_for_tls,
    load_all_sites, render_detail, render_home, render_list, render_llms_txt, render_robots_txt,
    render_sitemap_xml, resolve_site_by_host, DetailOptions, ListQuery, PortalOutcome, PortalRequestMeta,
    PortalSiteRecord, SqlParam,
};
use crate::state::AppState;
use crate::util::js_encode_uri_component;
use crate::widget::check_rate_limit;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sqlx::Row;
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

fn extract_req_meta(headers: &HeaderMap, uri: &Uri, mode: &str) -> PortalRequestMeta {
    let raw_proto = {
        let v = header_first(headers, "x-forwarded-proto");
        if v.is_empty() { "http".to_string() } else { v }
    };
    let protocol = if raw_proto == "https" { "https" } else { "http" }.to_string();
    let mut host = header_first(headers, "x-forwarded-host");
    if host.is_empty() {
        host = header_first(headers, "host");
    }
    if host.is_empty() {
        host = "127.0.0.1:8788".to_string();
    }
    let raw_path = uri.path().to_string();
    let raw_qs = uri.query().unwrap_or("").to_string();
    let normalized_path = if mode == "custom_domain" {
        let stripped = raw_path
            .strip_prefix("/_portal")
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            .unwrap_or(&raw_path);
        if stripped.is_empty() { "/".to_string() } else { stripped.to_string() }
    } else {
        raw_path
    };
    PortalRequestMeta {
        mode: mode.to_string(),
        host,
        protocol,
        request_path: normalized_path,
        query_string: raw_qs,
    }
}

fn client_ip(headers: &HeaderMap, peer: &SocketAddr) -> String {
    let xff = header_first(headers, "x-forwarded-for");
    if !xff.is_empty() {
        return xff;
    }
    peer.ip().to_string()
}

fn send_outcome(outcome: PortalOutcome) -> Response {
    match outcome {
        PortalOutcome::Redirect { status, location } => {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::FOUND);
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            if let Ok(hv) = HeaderValue::from_str(&location) {
                resp.headers_mut().insert(LOCATION, hv);
            }
            resp
        }
        PortalOutcome::NotFound { message } => {
            let mut resp = (
                StatusCode::NOT_FOUND,
                Json(json!({"statusCode": 404, "message": message})),
            )
                .into_response();
            resp.headers_mut().insert(
                "x-robots-tag",
                HeaderValue::from_static("noindex, nofollow"),
            );
            resp
        }
        PortalOutcome::Html { status, html, noindex } => {
            let mut resp = Response::new(Body::from(html));
            *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
            let h = resp.headers_mut();
            h.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
            h.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            if noindex {
                h.insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
            }
            resp
        }
    }
}

fn query_str(q: &HashMap<String, String>, key: &str) -> Option<String> {
    q.get(key).cloned()
}

fn query_page(q: &HashMap<String, String>) -> Option<f64> {
    q.get("page").map(|p| {
        let t = p.trim();
        if t.is_empty() {
            f64::NAN
        } else {
            t.parse::<f64>().unwrap_or(f64::NAN)
        }
    })
}

fn list_query(q: &HashMap<String, String>) -> ListQuery {
    ListQuery {
        q: query_str(q, "q"),
        category: query_str(q, "category"),
        tag: query_str(q, "tag"),
        sort: query_str(q, "sort"),
        page: query_page(q),
    }
}

fn find_site(all_sites: &[PortalSiteRecord], site_key: &str) -> Option<PortalSiteRecord> {
    all_sites.iter().find(|s| s.site_key == site_key).cloned()
}

fn xml_response(status: u16, xml: &str) -> Response {
    if status != 200 {
        return (StatusCode::from_u16(status).unwrap_or(StatusCode::NOT_FOUND), "Not Found").into_response();
    }
    let mut resp = Response::new(Body::from(xml.to_string()));
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    resp
}

// ---- Default system path mode ----

pub async fn render_global_home(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let _ = peer;
    let req_meta = extract_req_meta(&headers, &uri, "global_hub");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_all_sites(&state, &platform, platform_tenant_id()).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let has_filter = ["q", "category", "tag", "sort", "page"].iter().any(|k| q.get(*k).map(|v| !v.is_empty()).unwrap_or(false));
    let outcome = if has_filter {
        render_list(&state, &req_meta, None, &platform, &all_sites, &list_query(&q), false).await
    } else {
        render_home(&state, &req_meta, None, &platform, &all_sites, false).await
    };
    match outcome {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_global_list(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "global_hub");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_all_sites(&state, &platform, platform_tenant_id()).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    match render_list(&state, &req_meta, None, &platform, &all_sites, &list_query(&q), false).await {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_global_category(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(category): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "global_hub");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_all_sites(&state, &platform, platform_tenant_id()).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let lq = ListQuery {
        q: query_str(&q, "q"),
        category: Some(category),
        tag: None,
        sort: query_str(&q, "sort"),
        page: query_page(&q),
    };
    match render_list(&state, &req_meta, None, &platform, &all_sites, &lq, false).await {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_global_tag(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(tag): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "global_hub");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_all_sites(&state, &platform, platform_tenant_id()).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let lq = ListQuery {
        q: query_str(&q, "q"),
        category: None,
        tag: Some(tag),
        sort: query_str(&q, "sort"),
        page: query_page(&q),
    };
    match render_list(&state, &req_meta, None, &platform, &all_sites, &lq, false).await {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

async fn site_render_home(
    state: Arc<AppState>,
    headers: HeaderMap,
    uri: Uri,
    site_key: String,
    q: HashMap<String, String>,
    force_list: bool,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "site_path");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_sites_for_site_key(&state, &platform, &site_key).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let Some(site) = find_site(&all_sites, &site_key) else {
        return send_outcome(PortalOutcome::NotFound { message: "Site not found".to_string() });
    };
    let has_filter = ["q", "category", "tag", "sort", "page"].iter().any(|k| q.get(*k).map(|v| !v.is_empty()).unwrap_or(false));
    let outcome = if force_list || has_filter {
        render_list(&state, &req_meta, Some(&site), &platform, &all_sites, &list_query(&q), false).await
    } else {
        render_home(&state, &req_meta, Some(&site), &platform, &all_sites, false).await
    };
    match outcome {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_site_home(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(site_key): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    site_render_home(state, headers, uri, site_key, q, false).await
}

pub async fn render_site_list(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(site_key): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    site_render_home(state, headers, uri, site_key, q, true).await
}

pub async fn render_site_category(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path((site_key, category)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "site_path");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_sites_for_site_key(&state, &platform, &site_key).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let Some(site) = find_site(&all_sites, &site_key) else {
        return send_outcome(PortalOutcome::NotFound { message: "Site not found".to_string() });
    };
    let lq = ListQuery {
        q: query_str(&q, "q"),
        category: Some(category),
        tag: None,
        sort: query_str(&q, "sort"),
        page: query_page(&q),
    };
    match render_list(&state, &req_meta, Some(&site), &platform, &all_sites, &lq, false).await {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_site_tag(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path((site_key, tag)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "site_path");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_sites_for_site_key(&state, &platform, &site_key).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let Some(site) = find_site(&all_sites, &site_key) else {
        return send_outcome(PortalOutcome::NotFound { message: "Site not found".to_string() });
    };
    let lq = ListQuery {
        q: query_str(&q, "q"),
        category: None,
        tag: Some(tag),
        sort: query_str(&q, "sort"),
        page: query_page(&q),
    };
    match render_list(&state, &req_meta, Some(&site), &platform, &all_sites, &lq, false).await {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_site_detail(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path((site_key, slug)): Path<(String, String)>,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "site_path");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_sites_for_site_key(&state, &platform, &site_key).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let Some(site) = find_site(&all_sites, &site_key) else {
        return send_outcome(PortalOutcome::NotFound { message: "Site not found".to_string() });
    };
    let opts = DetailOptions {
        increment_views: true,
        allow_non_public: false,
        skip_access_check: false,
    };
    match render_detail(&state, &req_meta, Some(&site), &slug, &platform, &all_sites, &opts).await {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_site_sitemap(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(site_key): Path<String>,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "site_path");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_sites_for_site_key(&state, &platform, &site_key).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let Some(site) = find_site(&all_sites, &site_key) else {
        return send_outcome(PortalOutcome::NotFound { message: "Site not found".to_string() });
    };
    match render_sitemap_xml(&state, &req_meta, Some(&site), &platform).await {
        Ok((st, xml)) => xml_response(st, &xml),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_legacy_detail(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(slug): Path<String>,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "global_hub");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let all_sites = match load_all_sites(&state, &platform, platform_tenant_id()).await {
        Ok(s) => s,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    let opts = DetailOptions {
        increment_views: true,
        allow_non_public: false,
        skip_access_check: false,
    };
    match render_detail(&state, &req_meta, None, &slug, &platform, &all_sites, &opts).await {
        Ok(o) => send_outcome(o),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

pub async fn render_global_sitemap(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let req_meta = extract_req_meta(&headers, &uri, "global_hub");
    let platform = match get_platform_settings(&state).await {
        Ok(p) => p,
        Err(e) => return ApiError::Internal(e).into_response(),
    };
    match render_sitemap_xml(&state, &req_meta, None, &platform).await {
        Ok((st, xml)) => xml_response(st, &xml),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

// ---- Custom domain portal (/_portal + /_portal/*path) ----

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

async fn resolve_custom_domain(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<(PortalRequestMeta, Vec<PortalSiteRecord>, crate::faq_portal_config::FullFaqSettings, PortalSiteRecord), Response> {
    let req_meta = extract_req_meta(headers, uri, "custom_domain");
    let resolved = match resolve_site_by_host(state, &req_meta.host).await {
        Ok(Some(r)) => r,
        Ok(None) => return Err(send_outcome(PortalOutcome::NotFound { message: "No FAQ site bound to this domain".to_string() })),
        Err(e) => return Err(ApiError::Internal(e).into_response()),
    };
    let (site, _matched, platform) = resolved;
    let all_sites = match load_all_sites(state, &platform, &site.tenant_id).await {
        Ok(s) => s,
        Err(e) => return Err(ApiError::Internal(e).into_response()),
    };
    Ok((req_meta, all_sites, platform, site))
}

pub async fn portal_dispatch(
    State(state): State<Arc<AppState>>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let raw_path = uri.path().to_string();
    let stripped = raw_path
        .strip_prefix("/_portal")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .unwrap_or(&raw_path);
    let sub = if stripped.is_empty() { "/" } else { stripped };
    let mut host_for_match = header_first(&headers, "x-forwarded-host");
    if host_for_match.is_empty() {
        host_for_match = header_first(&headers, "host");
    }
    let chat_match = crate::chat_page_render::resolve_site_by_chat_host(&state, &host_for_match).await;

    if sub == "/" {
        if let Some(cm) = &chat_match {
            return crate::chat_page_render::render_standalone_page(
                &state,
                &headers,
                &cm.site_key,
                "custom_domain",
                &q,
            )
            .await;
        }
        let (req_meta, all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let has_filter = ["q", "category", "tag", "sort", "page"].iter().any(|k| q.get(*k).map(|v| !v.is_empty()).unwrap_or(false));
        let outcome = if has_filter {
            render_list(&state, &req_meta, Some(&site), &platform, &all_sites, &list_query(&q), false).await
        } else {
            render_home(&state, &req_meta, Some(&site), &platform, &all_sites, false).await
        };
        return match outcome {
            Ok(o) => send_outcome(o),
            Err(e) => ApiError::Internal(e).into_response(),
        };
    }
    if sub == "/favicon.ico" {
        return StatusCode::NO_CONTENT.into_response();
    }

    if sub == "/robots.txt" {
        if chat_match.is_some() {
            let mut resp = Response::new(Body::from("User-agent: *\nDisallow: /\n"));
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
            return resp;
        }
        let (req_meta, _all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let txt = render_robots_txt(&req_meta, Some(&site), &platform);
        let mut resp = Response::new(Body::from(txt));
        resp.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
        return resp;
    }
    if sub == "/llms.txt" {
        let (req_meta, _all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        return match render_llms_txt(&state, &req_meta, Some(&site), &platform).await {
            Ok((st, text)) => {
                if st != 200 {
                    return (StatusCode::from_u16(st).unwrap_or(StatusCode::NOT_FOUND), "Not Found").into_response();
                }
                let mut resp = Response::new(Body::from(text));
                resp.headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
                resp
            }
            Err(e) => ApiError::Internal(e).into_response(),
        };
    }
    if sub == "/sitemap.xml" {
        let (req_meta, _all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        return match render_sitemap_xml(&state, &req_meta, Some(&site), &platform).await {
            Ok((st, xml)) => xml_response(st, &xml),
            Err(e) => ApiError::Internal(e).into_response(),
        };
    }
    if sub == "/list" {
        let (req_meta, all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        return match render_list(&state, &req_meta, Some(&site), &platform, &all_sites, &list_query(&q), false).await {
            Ok(o) => send_outcome(o),
            Err(e) => ApiError::Internal(e).into_response(),
        };
    }
    if let Some(rest) = sub.strip_prefix("/category/") {
        let category = percent_decode(rest);
        let (req_meta, all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let lq = ListQuery {
            q: query_str(&q, "q"),
            category: Some(category),
            tag: None,
            sort: query_str(&q, "sort"),
            page: query_page(&q),
        };
        return match render_list(&state, &req_meta, Some(&site), &platform, &all_sites, &lq, false).await {
            Ok(o) => send_outcome(o),
            Err(e) => ApiError::Internal(e).into_response(),
        };
    }
    if let Some(rest) = sub.strip_prefix("/tag/") {
        let tag = percent_decode(rest);
        let (req_meta, all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let lq = ListQuery {
            q: query_str(&q, "q"),
            category: None,
            tag: Some(tag),
            sort: query_str(&q, "sort"),
            page: query_page(&q),
        };
        return match render_list(&state, &req_meta, Some(&site), &platform, &all_sites, &lq, false).await {
            Ok(o) => send_outcome(o),
            Err(e) => ApiError::Internal(e).into_response(),
        };
    }
    if let Some(rest) = sub.strip_prefix("/p/") {
        let slug = percent_decode(rest);
        let (req_meta, all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let opts = DetailOptions {
            increment_views: true,
            allow_non_public: false,
            skip_access_check: false,
        };
        return match render_detail(&state, &req_meta, Some(&site), &slug, &platform, &all_sites, &opts).await {
            Ok(o) => send_outcome(o),
            Err(e) => ApiError::Internal(e).into_response(),
        };
    }
    if let Some(rest) = sub.strip_prefix("/faq/p/") {
        let slug = percent_decode(rest);
        return send_outcome(PortalOutcome::Redirect {
            status: 301,
            location: format!("/p/{}", js_encode_uri_component(&slug)),
        });
    }

    // fallback: _portal/*path
    if chat_match.is_some() {
        if sub == "/favicon.ico" {
            return StatusCode::NO_CONTENT.into_response();
        }
        let raw_qs = uri.query().unwrap_or("");
        let location = if raw_qs.is_empty() { "/".to_string() } else { format!("/?{raw_qs}") };
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::FOUND;
        if let Ok(hv) = HeaderValue::from_str(&location) {
            resp.headers_mut().insert(LOCATION, hv);
        }
        return resp;
    }
    let (req_meta, _all_sites, platform, site) = match resolve_custom_domain(&state, &headers, &uri).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Some(blocked) = evaluate_access(&state, &req_meta, &platform, Some(&site), &req_meta.request_path) {
        return send_outcome(blocked);
    }
    send_outcome(PortalOutcome::NotFound { message: "Page not found on FAQ portal".to_string() })
}

async fn load_sites_for_site_key(
    state: &AppState,
    platform: &crate::faq_portal_config::FullFaqSettings,
    site_key: &str,
) -> Result<Vec<PortalSiteRecord>, String> {
    let tenant_id: Option<Uuid> = sqlx::query_scalar("SELECT tenant_id FROM sites WHERE site_key = $1")
        .bind(site_key)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let Some(tid) = tenant_id else {
        return Ok(vec![]);
    };
    load_all_sites(state, platform, &tid.to_string()).await
}

// ---- Public JSON / feedback / TLS endpoints ----

pub async fn list_public_faqs(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let platform = get_platform_settings(&state).await.map_err(ApiError::Internal)?;
    if !platform.module_enabled || !platform.public_portal_enabled {
        return Err(ApiError::NotFound("FAQ portal is disabled".into()));
    }
    let site_key = q.get("siteKey").cloned().filter(|s| !s.is_empty());
    let (target, tenant_id) = match &site_key {
        Some(sk) => {
            let all = load_sites_for_site_key(&state, &platform, sk)
                .await
                .map_err(ApiError::Internal)?;
            match all.into_iter().find(|s| &s.site_key == sk) {
                Some(s) => {
                    let t = s.tenant_id.clone();
                    (Some(s), t)
                }
                None => return Err(ApiError::NotFound("Site not found".into())),
            }
        }
        None => (None, platform_tenant_id().to_string()),
    };
    if target.is_none() && !platform.global_hub_enabled {
        return Err(ApiError::NotFound("Global FAQ hub is disabled".into()));
    }
    if let Some(t) = &target {
        if t.status == "paused" || !t.faq_config.faq_enabled || !t.faq_config.portal_enabled {
            return Err(ApiError::NotFound("Site FAQ portal is disabled".into()));
        }
    }

    let mut where_parts: Vec<String> = vec![
        "tenant_id = $1::uuid".into(),
        "status = 'published'".into(),
        "audience = 'public'".into(),
    ];
    let mut params: Vec<SqlParam> = vec![SqlParam::S(tenant_id)];
    if let Some(t) = &target {
        params.push(SqlParam::U(Uuid::parse_str(&t.id).map_err(|e| ApiError::Internal(e.to_string()))?));
        let n = params.len();
        if t.faq_config.include_global_faqs {
            where_parts.push(format!("(site_id = ${n} OR site_id IS NULL)"));
        } else {
            where_parts.push(format!("site_id = ${n}"));
        }
    }
    let q_text = q.get("q").cloned().unwrap_or_default();
    if !q_text.trim().is_empty() {
        params.push(SqlParam::S(format!("%{}%", q_text.trim())));
        let n = params.len();
        where_parts.push(format!("(question ILIKE ${n} OR summary ILIKE ${n})"));
    }
    let sql = format!(
        "SELECT id, site_id, slug, question, summary, category, keywords, version, page_views, updated_at
         FROM faq_documents WHERE {} ORDER BY question_hit_count DESC, updated_at DESC LIMIT 50",
        where_parts.join(" AND ")
    );
    let rows = bind_params(sqlx::query(&sql), &params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let base_url = if let Some(t) = &target {
        if let Some(pd) = &t.primary_domain {
            format!("{}://{}/p/", pd.protocol, pd.domain)
        } else {
            format!("/faq/site/{}/p/", js_encode_uri_component(&t.site_key))
        }
    } else {
        "/faq/p/".to_string()
    };

    let mut items: Vec<Value> = Vec::new();
    for r in &rows {
        let id: Uuid = r.try_get("id").unwrap_or_default();
        let slug: String = r.try_get("slug").unwrap_or_default();
        let updated = row_iso_pub(r, "updated_at");
        let keywords: Vec<String> = r.try_get("keywords").unwrap_or_default();
        let version: i32 = r.try_get::<Option<i32>, _>("version").ok().flatten().unwrap_or(1);
        let page_views: i32 = r.try_get::<Option<i32>, _>("page_views").ok().flatten().unwrap_or(0);
        items.push(json!({
            "id": id.to_string(),
            "slug": slug,
            "url": format!("{base_url}{}", js_encode_uri_component(&slug)),
            "question": r.try_get::<String, _>("question").unwrap_or_default(),
            "summary": r.try_get::<String, _>("summary").unwrap_or_default(),
            "category": r.try_get::<String, _>("category").unwrap_or_default(),
            "keywords": keywords,
            "version": version,
            "pageViews": page_views,
            "updatedAt": updated,
        }));
    }
    Ok(Json(json!({ "items": items })))
}

fn row_iso_pub(row: &sqlx::postgres::PgRow, col: &str) -> String {
    let dt: Option<chrono::DateTime<chrono::Utc>> = row.try_get(col).ok().flatten();
    dt.map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub async fn submit_public_feedback(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let platform = get_platform_settings(&state).await.map_err(ApiError::Internal)?;
    if !platform.module_enabled || !platform.public_portal_enabled {
        return Err(ApiError::NotFound("FAQ portal is disabled".into()));
    }
    let ip = client_ip(&headers, &peer);
    let Some(mut redis) = state.redis.clone() else {
        return Err(ApiError::Internal("redis unavailable".into()));
    };
    let rl = check_rate_limit(&mut redis, &format!("faq-fb:{slug}:{ip}"), 15, 60)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !rl.allowed {
        return Err(ApiError::TooManyRequests("提交过于频繁，请稍后再试".into()));
    }
    let parsed: Value = serde_json::from_slice(&body).map_err(|_| ApiError::BadRequest("Invalid feedback payload".into()))?;
    let helpful = match parsed.get("helpful") {
        Some(Value::Bool(b)) => *b,
        _ => return Err(ApiError::BadRequest("Invalid feedback payload".into())),
    };

    let mut req_host = header_first(&headers, "x-forwarded-host");
    if req_host.is_empty() {
        req_host = header_first(&headers, "host");
    }
    let bound = resolve_site_by_host(&state, &req_host).await.map_err(ApiError::Internal)?;
    let feedback_tenant = bound
        .as_ref()
        .map(|(s, _, _)| s.tenant_id.clone())
        .unwrap_or_else(|| platform_tenant_id().to_string());

    let faq_row = sqlx::query(
        "SELECT id, site_id FROM faq_documents WHERE tenant_id = $1::uuid AND slug = $2 AND status = 'published' AND audience = 'public' LIMIT 1",
    )
    .bind(&feedback_tenant)
    .bind(&slug)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(faq_row) = faq_row else {
        return Err(ApiError::NotFound("FAQ not found".into()));
    };
    let faq_id: Uuid = faq_row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
    let faq_site_id: Option<Uuid> = faq_row.try_get("site_id").ok().flatten();
    if let Some((bound_site, _matched, _platform)) = bound {
        let belongs = faq_site_id.map(|u| u.to_string()).as_deref() == Some(bound_site.id.as_str())
            || (bound_site.faq_config.include_global_faqs && faq_site_id.is_none());
        if !belongs {
            return Err(ApiError::NotFound("FAQ not found for this domain".into()));
        }
        if bound_site.status == "paused"
            || !bound_site.faq_config.faq_enabled
            || !bound_site.faq_config.portal_enabled
        {
            return Err(ApiError::NotFound("FAQ portal is disabled for this site".into()));
        }
    } else if let Some(sid) = faq_site_id {
        let sites = load_all_sites(&state, &platform, &feedback_tenant)
            .await
            .map_err(ApiError::Internal)?;
        if let Some(owner) = sites.iter().find(|s| s.id == sid.to_string()) {
            if owner.status == "paused" || !owner.faq_config.faq_enabled || !owner.faq_config.portal_enabled {
                return Err(ApiError::NotFound("FAQ portal is disabled for this site".into()));
            }
        }
    }

    let sql = if helpful {
        "UPDATE faq_documents SET helpful_yes = helpful_yes + 1 WHERE id = $1 RETURNING helpful_yes, helpful_no"
    } else {
        "UPDATE faq_documents SET helpful_no = helpful_no + 1 WHERE id = $1 RETURNING helpful_yes, helpful_no"
    };
    let row = sqlx::query(sql)
        .bind(faq_id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let helpful_yes: i32 = row.try_get("helpful_yes").unwrap_or(0);
    let helpful_no: i32 = row.try_get("helpful_no").unwrap_or(0);
    Ok(Json(json!({
        "ok": true,
        "helpfulYes": helpful_yes,
        "helpfulNo": helpful_no,
    })))
}

pub async fn allow_tls(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let ip = client_ip(&headers, &peer);
    if let Some(mut redis) = state.redis.clone() {
        match check_rate_limit(&mut redis, &format!("faq-tls-ask:{ip}"), 120, 60).await {
            Ok(rl) if !rl.allowed => {
                return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"allowed": false, "message": "Too many requests"}))).into_response();
            }
            _ => {}
        }
    }
    let domain = q.get("domain").cloned().unwrap_or_default();
    let allowed = is_custom_domain_allowed_for_tls(&state, &domain).await;
    if !allowed {
        return (StatusCode::NOT_FOUND, Json(json!({"allowed": false}))).into_response();
    }
    (StatusCode::OK, Json(json!({"allowed": true, "domain": domain}))).into_response()
}

// keep unused imports referenced
#[allow(dead_code)]
async fn _unused(state: &AppState, _meta: &PortalRequestMeta, _site: Option<&PortalSiteRecord>) {
    let _ = (build_disabled_outcome(state, _meta, _site, "not_found", "", 302, false, "default"),);
}
