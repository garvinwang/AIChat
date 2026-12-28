//! Port of apps/ai-engine/app/gateway.py: multi-provider LLM gateway with tenant/site
//! scene routing, encrypted `ai_providers.*_enc` decryption (P0 AES), chat completion /
//! streaming / embeddings / rerank, and OpenAI-compatible / Anthropic / Gemini protocols.

use crate::config::Config;
use crate::crypto::decrypt_secret_with_key;
use crate::util::{js_number_to_string, js_string};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    pub provider_type: String,
    pub base_url: String,
    pub api_key: String,
    pub extra_headers: Vec<(String, String)>,
    pub timeout_ms: i64,
    pub max_retries: i64,
    pub enabled: bool,
    pub models: Vec<Value>,
    pub health_status: String,
}

#[derive(Clone, Debug)]
struct RouteRow {
    scene: String,
    site_id: Option<String>,
    primary_provider_id: Option<String>,
    primary_model: Option<String>,
    fallback_provider_id: Option<String>,
    fallback_model: Option<String>,
    temperature: f64,
    max_tokens: i64,
    timeout_ms: i64,
    daily_token_limit: Option<i64>,
    enabled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Providers {
    list: Vec<ProviderConfig>,
}

impl Providers {
    fn get(&self, id: &str) -> Option<ProviderConfig> {
        self.list.iter().find(|p| p.id == id).cloned()
    }
}

#[derive(Clone, Debug)]
pub struct SceneRouteConfig {
    pub scene: String,
    pub site_id: Option<String>,
    pub primary_provider: Option<ProviderConfig>,
    pub primary_model: Option<String>,
    pub fallback_provider: Option<ProviderConfig>,
    pub fallback_model: Option<String>,
    pub temperature: f64,
    pub max_tokens: i64,
    pub timeout_ms: i64,
    pub daily_token_limit: Option<i64>,
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct Attempt {
    pub provider: ProviderConfig,
    pub model: String,
    pub is_fallback: bool,
}

#[derive(Clone, Debug)]
pub enum StreamEvent {
    Delta(String),
    Meta(Value),
}

impl StreamEvent {
    pub fn to_json(&self) -> Value {
        match self {
            StreamEvent::Delta(t) => json!(["delta", t]),
            StreamEvent::Meta(v) => json!(["meta", v]),
        }
    }
}

struct CachedTenant {
    loaded_at: Instant,
    providers: Providers,
    routes: Vec<RouteRow>,
}

pub struct RuntimeResolver {
    pool: PgPool,
    master_key: [u8; 32],
    ttl: Duration,
    cache: Mutex<HashMap<String, CachedTenant>>,
    pub llm_api_key: String,
    pub llm_base_url: String,
    pub llm_model: String,
}

impl RuntimeResolver {
    pub fn from_config(pool: PgPool, cfg: &Config) -> Self {
        Self {
            pool,
            master_key: cfg.master_key,
            ttl: Duration::from_secs(30),
            cache: Mutex::new(HashMap::new()),
            llm_api_key: cfg.llm_api_key.clone(),
            llm_base_url: cfg.llm_base_url.clone(),
            llm_model: cfg.llm_model.clone(),
        }
    }

    pub fn new(
        pool: PgPool,
        master_key: [u8; 32],
        llm_api_key: String,
        llm_base_url: String,
        llm_model: String,
    ) -> Self {
        Self {
            pool,
            master_key,
            ttl: Duration::from_secs(30),
            cache: Mutex::new(HashMap::new()),
            llm_api_key,
            llm_base_url,
            llm_model,
        }
    }

    pub fn invalidate(&self, tenant_id: Option<&str>) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        match tenant_id {
            Some(t) if !t.is_empty() && t != crate::tenant::platform_tenant_id() => {
                guard.remove(t);
            }
            // Platform providers/routes changed: customer tenants inherit them, so clear all.
            _ => guard.clear(),
        }
    }

    /// Load providers/routes for a tenant. Customer tenants without their own enabled
    /// providers inherit the platform tenant's providers (and default routes when they
    /// have none of their own). Usage is still logged under the calling tenant.
    async fn load_tenant(&self, tenant_id: &str) -> (Providers, Vec<RouteRow>) {
        let (mut providers, mut routes) = self.load_tenant_raw(tenant_id).await;
        let platform = crate::tenant::platform_tenant_id();
        if tenant_id != platform && !providers.list.iter().any(|p| p.enabled) {
            let (platform_providers, platform_routes) = self.load_tenant_raw(platform).await;
            if platform_providers.list.iter().any(|p| p.enabled) {
                providers = platform_providers;
                if routes.is_empty() {
                    routes = platform_routes;
                }
            }
        }
        (providers, routes)
    }

    async fn load_tenant_raw(&self, tenant_id: &str) -> (Providers, Vec<RouteRow>) {
        {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = guard.get(tenant_id) {
                if c.loaded_at.elapsed() < self.ttl {
                    return (c.providers.clone(), c.routes.clone());
                }
            }
        }
        let now = Instant::now();
        let mut providers = Providers::default();
        let mut routes: Vec<RouteRow> = Vec::new();

        let provider_rows = match sqlx::query(
            "SELECT id::text AS id, name, provider_type, base_url, api_key_enc, extra_headers_enc,
                    timeout_ms, max_retries, enabled, models_json, health_status
             FROM ai_providers
             WHERE tenant_id = $1::uuid
             ORDER BY CASE WHEN health_status = 'healthy' THEN 0 ELSE 1 END, created_at ASC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        {
            Ok(rows) => rows,
            Err(_) => return (providers, routes),
        };

        for row in &provider_rows {
            let id: String = row.try_get("id").unwrap_or_default();
            let name: String = row.try_get("name").unwrap_or_default();
            let provider_type: String = row.try_get("provider_type").unwrap_or_default();
            let base_url: String = row
                .try_get::<Option<String>, _>("base_url")
                .ok()
                .flatten()
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_string();
            let api_key_enc: String = row.try_get("api_key_enc").unwrap_or_default();
            let api_key = decrypt_secret_with_key(&self.master_key, &api_key_enc).unwrap_or_default();
            let extra_headers_enc: Option<String> = row
                .try_get::<Option<String>, _>("extra_headers_enc")
                .ok()
                .flatten();
            let mut extra_headers: Vec<(String, String)> = Vec::new();
            if let Some(enc) = extra_headers_enc.filter(|s| !s.is_empty()) {
                if let Ok(plain) = decrypt_secret_with_key(&self.master_key, &enc) {
                    let plain = if plain.is_empty() { "{}".to_string() } else { plain };
                    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&plain) {
                        for (k, v) in obj {
                            extra_headers.push((k, js_string(Some(&v))));
                        }
                    }
                }
            }
            let timeout_raw: Option<i32> = row.try_get("timeout_ms").ok().flatten();
            let timeout_ms = match timeout_raw {
                Some(v) if v != 0 => v as i64,
                _ => 20000,
            };
            let retries_raw: Option<i32> = row.try_get("max_retries").ok().flatten();
            let max_retries = match retries_raw {
                Some(v) if v != 0 => v as i64,
                _ => 1,
            };
            let enabled: bool = row.try_get("enabled").unwrap_or(false);
            let models = match row.try_get::<Option<Value>, _>("models_json").ok().flatten() {
                Some(Value::Array(a)) => a,
                _ => Vec::new(),
            };
            let health_status = row
                .try_get::<Option<String>, _>("health_status")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "untested".to_string());
            providers.list.push(ProviderConfig {
                id,
                name,
                provider_type,
                base_url,
                api_key,
                extra_headers,
                timeout_ms,
                max_retries,
                enabled,
                models,
                health_status,
            });
        }

        let route_rows = match sqlx::query(
            "SELECT scene, site_id::text AS site_id, primary_provider_id::text AS primary_provider_id,
                    primary_model, fallback_provider_id::text AS fallback_provider_id, fallback_model,
                    temperature::float8 AS temperature, max_tokens, timeout_ms, daily_token_limit, enabled
             FROM ai_scene_routes
             WHERE tenant_id = $1::uuid",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        {
            Ok(rows) => rows,
            Err(_) => return (providers, routes),
        };

        for r in &route_rows {
            let scene: String = r.try_get("scene").unwrap_or_default();
            let site_id: Option<String> = r.try_get("site_id").ok().flatten();
            let primary_provider_id: Option<String> =
                r.try_get("primary_provider_id").ok().flatten();
            let primary_model: Option<String> = r.try_get("primary_model").ok().flatten();
            let fallback_provider_id: Option<String> =
                r.try_get("fallback_provider_id").ok().flatten();
            let fallback_model: Option<String> = r.try_get("fallback_model").ok().flatten();
            let temperature: f64 = r
                .try_get::<Option<f64>, _>("temperature")
                .ok()
                .flatten()
                .unwrap_or(0.2);
            let max_tokens_raw: Option<i32> = r.try_get("max_tokens").ok().flatten();
            let max_tokens = match max_tokens_raw {
                Some(v) if v != 0 => v as i64,
                _ => 1024,
            };
            let timeout_raw: Option<i32> = r.try_get("timeout_ms").ok().flatten();
            let timeout_ms = match timeout_raw {
                Some(v) if v != 0 => v as i64,
                _ => 20000,
            };
            let daily_token_limit: Option<i64> = r
                .try_get::<Option<i32>, _>("daily_token_limit")
                .ok()
                .flatten()
                .map(|v| v as i64);
            let enabled: bool = r.try_get("enabled").unwrap_or(false);
            routes.push(RouteRow {
                scene,
                site_id,
                primary_provider_id,
                primary_model,
                fallback_provider_id,
                fallback_model,
                temperature,
                max_tokens,
                timeout_ms,
                daily_token_limit,
                enabled,
            });
        }

        let guard_cache = CachedTenant {
            loaded_at: now,
            providers: providers.clone(),
            routes: routes.clone(),
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tenant_id.to_string(), guard_cache);
        (providers, routes)
    }

    pub async fn get_provider(&self, tenant_id: &str, provider_id: &str) -> Option<ProviderConfig> {
        let (providers, _) = self.load_tenant(tenant_id).await;
        providers.get(provider_id)
    }

    pub fn is_provider_callable(p: Option<&ProviderConfig>) -> bool {
        let Some(p) = p else { return false };
        if !p.enabled || p.base_url.is_empty() {
            return false;
        }
        if (p.provider_type == "anthropic" || p.provider_type == "gemini") && p.api_key.is_empty() {
            return false;
        }
        true
    }

    fn pick_auto_chat_provider(&self, providers: &Providers) -> Option<(ProviderConfig, String)> {
        let mut ordered: Vec<&ProviderConfig> = providers.list.iter().collect();
        ordered.sort_by_key(|p| if p.health_status == "healthy" { 0 } else { 1 });
        for p in ordered {
            if !Self::is_provider_callable(Some(p)) {
                continue;
            }
            let mut chosen = String::new();
            for m in &p.models {
                let Some(obj) = m.as_object() else { continue };
                let id = match obj.get("id") {
                    Some(v) => py_str_value(Some(v), ""),
                    None => String::new(),
                };
                let id = id.trim().to_string();
                if id.is_empty() {
                    continue;
                }
                let caps: Vec<String> = match obj.get("capabilities") {
                    Some(Value::Array(a)) if !a.is_empty() => {
                        a.iter().map(|x| js_string(Some(x))).collect()
                    }
                    _ => vec!["chat".to_string()],
                };
                if caps.iter().any(|c| c == "chat") {
                    chosen = id;
                    break;
                }
            }
            if !chosen.is_empty() {
                return Some((p.clone(), chosen));
            }
        }
        None
    }

    pub async fn resolve_route(
        &self,
        tenant_id: &str,
        scene: &str,
        site_id: Option<&str>,
    ) -> SceneRouteConfig {
        let (providers, routes) = self.load_tenant(tenant_id).await;
        let mut chosen: Option<&RouteRow> = None;
        if let Some(sid) = site_id.filter(|s| !s.is_empty()) {
            let site_override = routes
                .iter()
                .find(|r| r.scene == scene && r.site_id.as_deref() == Some(sid));
            if let Some(so) = site_override {
                let bound = truthy_opt(&so.primary_provider_id) && truthy_opt(&so.primary_model);
                if !so.enabled || bound {
                    chosen = Some(so);
                }
            }
        }
        if chosen.is_none() {
            chosen = routes
                .iter()
                .find(|r| r.scene == scene && r.site_id.is_none());
        }

        if let Some(c) = chosen {
            if !c.enabled {
                return SceneRouteConfig {
                    scene: scene.to_string(),
                    site_id: c.site_id.clone(),
                    primary_provider: None,
                    primary_model: None,
                    fallback_provider: None,
                    fallback_model: None,
                    temperature: c.temperature,
                    max_tokens: c.max_tokens,
                    timeout_ms: c.timeout_ms,
                    daily_token_limit: c.daily_token_limit,
                    enabled: false,
                };
            }
            let mut p_primary = c
                .primary_provider_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(|id| providers.get(id));
            if let Some(p) = &p_primary {
                if !p.enabled {
                    p_primary = None;
                }
            }
            let mut p_fallback = c
                .fallback_provider_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(|id| providers.get(id));
            if let Some(p) = &p_fallback {
                if !p.enabled {
                    p_fallback = None;
                }
            }
            return SceneRouteConfig {
                scene: scene.to_string(),
                site_id: c.site_id.clone(),
                primary_provider: p_primary,
                primary_model: c.primary_model.clone(),
                fallback_provider: p_fallback,
                fallback_model: c.fallback_model.clone(),
                temperature: c.temperature,
                max_tokens: c.max_tokens,
                timeout_ms: c.timeout_ms,
                daily_token_limit: c.daily_token_limit,
                enabled: true,
            };
        }

        SceneRouteConfig {
            scene: scene.to_string(),
            site_id: None,
            primary_provider: None,
            primary_model: None,
            fallback_provider: None,
            fallback_model: None,
            temperature: 0.2,
            max_tokens: 1024,
            timeout_ms: 20000,
            daily_token_limit: None,
            enabled: true,
        }
    }

    pub async fn resolve_chat_attempts(
        &self,
        tenant_id: &str,
        scene: &str,
        site_id: Option<&str>,
    ) -> (SceneRouteConfig, Vec<Attempt>) {
        let route = self.resolve_route(tenant_id, scene, site_id).await;
        if !route.enabled {
            return (route, Vec::new());
        }
        let mut attempts: Vec<Attempt> = Vec::new();
        if Self::is_provider_callable(route.primary_provider.as_ref())
            && truthy_opt(&route.primary_model)
        {
            attempts.push(Attempt {
                provider: route.primary_provider.clone().unwrap(),
                model: route.primary_model.clone().unwrap(),
                is_fallback: false,
            });
        }
        if Self::is_provider_callable(route.fallback_provider.as_ref())
            && truthy_opt(&route.fallback_model)
        {
            attempts.push(Attempt {
                provider: route.fallback_provider.clone().unwrap(),
                model: route.fallback_model.clone().unwrap(),
                is_fallback: true,
            });
        }

        if attempts.is_empty()
            && matches!(
                scene,
                "chat_reply"
                    | "intent_router"
                    | "agent_copilot"
                    | "auto_analysis"
                    | "faq_generation"
                    | "lead_extraction"
            )
        {
            let (providers, _) = self.load_tenant(tenant_id).await;
            if let Some((p, model)) = self.pick_auto_chat_provider(&providers) {
                attempts.push(Attempt {
                    provider: p,
                    model,
                    is_fallback: false,
                });
            }
        }

        if attempts.is_empty() && !self.llm_api_key.is_empty() {
            let env_prov = ProviderConfig {
                id: "env".to_string(),
                name: "ENV_DEFAULT".to_string(),
                provider_type: "openai_compatible".to_string(),
                base_url: self.llm_base_url.clone(),
                api_key: self.llm_api_key.clone(),
                extra_headers: Vec::new(),
                timeout_ms: 20000,
                max_retries: 1,
                enabled: true,
                models: Vec::new(),
                health_status: "untested".to_string(),
            };
            attempts.push(Attempt {
                provider: env_prov,
                model: self.llm_model.clone(),
                is_fallback: false,
            });
        }
        (route, attempts)
    }

    pub async fn has_any_configured_chat_provider(
        &self,
        tenant_id: &str,
        site_id: Option<&str>,
    ) -> bool {
        let (_, attempts) = self.resolve_chat_attempts(tenant_id, "chat_reply", site_id).await;
        !attempts.is_empty()
    }

    pub async fn get_active_chat_runtime(&self, tenant_id: &str, site_id: Option<&str>) -> Value {
        let (_, attempts) = self.resolve_chat_attempts(tenant_id, "chat_reply", site_id).await;
        match attempts.first() {
            None => json!({"configured": false, "providerName": null, "model": null}),
            Some(a) => json!({
                "configured": true,
                "providerName": a.provider.name,
                "model": a.model,
            }),
        }
    }

    pub async fn get_active_embedding_runtime(
        &self,
        tenant_id: &str,
        site_id: Option<&str>,
    ) -> Value {
        let route = self.resolve_route(tenant_id, "embedding", site_id).await;
        if !route.enabled {
            return json!({"configured": false, "providerId": null, "providerName": null, "model": null});
        }
        if Self::is_provider_callable(route.primary_provider.as_ref())
            && truthy_opt(&route.primary_model)
        {
            let p = route.primary_provider.as_ref().unwrap();
            return json!({
                "configured": true,
                "providerId": p.id,
                "providerName": p.name,
                "model": route.primary_model,
            });
        }
        if Self::is_provider_callable(route.fallback_provider.as_ref())
            && truthy_opt(&route.fallback_model)
        {
            let p = route.fallback_provider.as_ref().unwrap();
            return json!({
                "configured": true,
                "providerId": p.id,
                "providerName": p.name,
                "model": route.fallback_model,
            });
        }
        json!({"configured": false, "providerId": null, "providerName": null, "model": null})
    }
}

fn truthy_opt(v: &Option<String>) -> bool {
    matches!(v, Some(s) if !s.is_empty())
}

fn py_str_value(v: Option<&Value>, default: &str) -> String {
    match v {
        None => default.to_string(),
        Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(Value::Number(n)) => n
            .as_f64()
            .map(js_number_to_string)
            .unwrap_or_else(|| n.to_string()),
        Some(Value::String(s)) => s.clone(),
        Some(other) => js_string(Some(other)),
    }
}

fn py_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                0
            }
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            t.parse::<i64>()
                .ok()
                .or_else(|| t.parse::<f64>().ok().map(|f| f.trunc() as i64))
                .unwrap_or(0)
        }
        _ => 0,
    }
}

fn py_float(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn headers_set(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    headers.push((name.to_string(), value.to_string()));
}

fn headers_setdefault(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
        headers.push((name.to_string(), value.to_string()));
    }
}

fn build_headers(pairs: &[(String, String)]) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in pairs {
        if let (Ok(name), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            map.insert(name, val);
        }
    }
    map
}

#[derive(Debug, Clone)]
pub struct GwError {
    pub py_type: &'static str,
    pub message: String,
    pub http_status: Option<u16>,
    pub http_body: String,
}

impl GwError {
    fn from_reqwest(e: reqwest::Error) -> Self {
        let py_type = if e.is_timeout() {
            "ReadTimeout"
        } else if e.is_connect() {
            "ConnectError"
        } else {
            "RequestError"
        };
        Self {
            py_type,
            message: e.to_string(),
            http_status: None,
            http_body: String::new(),
        }
    }

    fn http_status(code: u16, reason: &str, url: &str, body: String) -> Self {
        let label = if code >= 500 {
            "Server error"
        } else {
            "Client error"
        };
        let message = format!(
            "{label} '{code} {reason}' for url '{url}'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{code}"
        );
        Self {
            py_type: "HTTPStatusError",
            message,
            http_status: Some(code),
            http_body: body,
        }
    }

    fn short(&self, n: usize) -> String {
        format!("{}: {}", self.py_type, truncate_chars(&self.message, n))
    }

    /// Python test_embedding() HTTPStatusError branch:
    /// `f"HTTP {status_code}: {body_preview or str(err)[:180]}"`.
    fn test_embedding_http_error(&self) -> Option<String> {
        let code = self.http_status?;
        let preview = truncate_chars(self.http_body.trim(), 200);
        let tail = if preview.is_empty() {
            truncate_chars(&self.message, 180)
        } else {
            preview
        };
        Some(format!("HTTP {code}: {tail}"))
    }
}

async fn ensure_success(resp: reqwest::Response, url: &str) -> Result<reqwest::Response, GwError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let code = status.as_u16();
    let reason = status.canonical_reason().unwrap_or("");
    let body = resp.text().await.unwrap_or_default();
    Err(GwError::http_status(code, reason, url, body))
}

async fn json_body(resp: reqwest::Response) -> Result<Value, GwError> {
    let bytes = resp.bytes().await.map_err(GwError::from_reqwest)?;
    serde_json::from_slice::<Value>(&bytes).map_err(|e| GwError {
        py_type: "JSONDecodeError",
        message: e.to_string(),
        http_status: None,
        http_body: String::new(),
    })
}

/// Adapt any embedding vector to fixed 1536 dims while preserving cosine similarity.
pub fn normalize_embedding_1536(vec: &[f64]) -> (Vec<f64>, usize) {
    let orig_dim = vec.len();
    if orig_dim == 0 {
        return (Vec::new(), 0);
    }
    if orig_dim == 1536 {
        return (vec.to_vec(), orig_dim);
    }
    if orig_dim < 1536 {
        let sum: f64 = vec.iter().map(|x| x * x).sum();
        let n = sum.sqrt();
        let norm = if n == 0.0 { 1.0 } else { n };
        let mut out: Vec<f64> = vec.iter().map(|x| x / norm).collect();
        out.resize(1536, 0.0);
        return (out, orig_dim);
    }
    let sliced = &vec[..1536];
    let sum: f64 = sliced.iter().map(|x| x * x).sum();
    let n = sum.sqrt();
    let norm = if n == 0.0 { 1.0 } else { n };
    (sliced.iter().map(|x| x / norm).collect(), orig_dim)
}

pub struct ProviderGateway {
    pub resolver: Arc<RuntimeResolver>,
    pool: PgPool,
    http: reqwest::Client,
}

impl ProviderGateway {
    pub fn new(resolver: Arc<RuntimeResolver>, pool: PgPool, http: reqwest::Client) -> Self {
        Self {
            resolver,
            pool,
            http,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn log_usage(
        &self,
        tenant_id: &str,
        site_id: Option<&str>,
        scene: &str,
        provider_id: Option<&str>,
        provider_name: &str,
        model: &str,
        prompt_tokens: i64,
        completion_tokens: i64,
        latency_ms: i64,
        status: &str,
        error_code: Option<&str>,
    ) {
        let err_code = error_code.map(|s| truncate_chars(s, 240));
        let total = prompt_tokens + completion_tokens;
        let _ = sqlx::query(
            "INSERT INTO ai_usage_logs (
               tenant_id, site_id, scene, provider_id, provider_name, model,
               prompt_tokens, completion_tokens, total_tokens, latency_ms, status, error_code
             ) VALUES ($1::uuid, $2::uuid, $3, $4::uuid, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(tenant_id)
        .bind(site_id)
        .bind(scene)
        .bind(provider_id)
        .bind(provider_name)
        .bind(model)
        .bind(prompt_tokens)
        .bind(completion_tokens)
        .bind(total)
        .bind(latency_ms)
        .bind(status)
        .bind(err_code.as_deref())
        .execute(&self.pool)
        .await;
    }

    async fn check_daily_budget(&self, tenant_id: &str, scene: &str, limit: Option<i64>) -> bool {
        let Some(limit) = limit else { return true };
        if limit <= 0 {
            return true;
        }
        let row = sqlx::query(
            "SELECT COALESCE(SUM(total_tokens), 0)::bigint AS used
             FROM ai_usage_logs
             WHERE tenant_id = $1::uuid AND scene = $2 AND created_at >= date_trunc('day', NOW())",
        )
        .bind(tenant_id)
        .bind(scene)
        .fetch_optional(&self.pool)
        .await;
        match row {
            Ok(Some(r)) => {
                let used: i64 = r.try_get("used").unwrap_or(0);
                used < limit
            }
            _ => true,
        }
    }

    async fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
        timeout_s: f64,
    ) -> Result<reqwest::Response, GwError> {
        self.http
            .post(url)
            .headers(build_headers(headers))
            .timeout(Duration::from_secs_f64(timeout_s))
            .json(body)
            .send()
            .await
            .map_err(GwError::from_reqwest)
    }

    async fn post_json_value(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
        timeout_s: f64,
    ) -> Result<Value, GwError> {
        let resp = self.post_json(url, headers, body, timeout_s).await?;
        let resp = ensure_success(resp, url).await?;
        json_body(resp).await
    }

    async fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_s: f64,
    ) -> Result<Value, GwError> {
        let resp = self
            .http
            .get(url)
            .headers(build_headers(headers))
            .timeout(Duration::from_secs_f64(timeout_s))
            .send()
            .await
            .map_err(GwError::from_reqwest)?;
        let resp = ensure_success(resp, url).await?;
        json_body(resp).await
    }

    pub async fn call_chat_raw(
        &self,
        provider: &ProviderConfig,
        model: &str,
        messages: &[Value],
        temperature: f64,
        max_tokens: i64,
        timeout_ms: i64,
        json_mode: bool,
    ) -> Result<(String, i64, i64), GwError> {
        let timeout_s = (timeout_ms as f64 / 1000.0).clamp(3.0, 90.0);
        let mut headers = provider.extra_headers.clone();

        if provider.provider_type == "anthropic" {
            headers_set(&mut headers, "x-api-key", &provider.api_key);
            headers_setdefault(&mut headers, "anthropic-version", "2023-06-01");
            headers_set(&mut headers, "content-type", "application/json");
            let system_parts: Vec<String> = messages
                .iter()
                .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("system"))
                .map(|m| m.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string())
                .collect();
            let chat_msgs: Vec<Value> = messages
                .iter()
                .filter(|m| {
                    matches!(
                        m.get("role").and_then(|v| v.as_str()),
                        Some("user") | Some("assistant")
                    )
                })
                .map(|m| {
                    json!({
                        "role": m.get("role").and_then(|v| v.as_str()).unwrap_or(""),
                        "content": m.get("content").and_then(|v| v.as_str()).unwrap_or(""),
                    })
                })
                .collect();
            let mut body = Map::new();
            body.insert("model".into(), json!(model));
            body.insert("max_tokens".into(), json!(max_tokens));
            body.insert("temperature".into(), json!(temperature));
            body.insert(
                "messages".into(),
                if chat_msgs.is_empty() {
                    json!([{"role": "user", "content": "Hello"}])
                } else {
                    Value::Array(chat_msgs)
                },
            );
            if !system_parts.is_empty() {
                body.insert("system".into(), json!(system_parts.join("\n\n")));
            }
            let url = if provider.base_url.ends_with("/v1") {
                format!("{}/messages", provider.base_url)
            } else {
                format!("{}/v1/messages", provider.base_url)
            };
            let data = self
                .post_json_value(&url, &headers, &Value::Object(body), timeout_s)
                .await?;
            let text: String = data
                .get("content")
                .and_then(|v| v.as_array())
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("text"))
                        .map(|b| b.get("text").and_then(|v| v.as_str()).unwrap_or(""))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default()
                .trim()
                .to_string();
            let usage = data.get("usage");
            return Ok((
                text,
                py_int(usage.and_then(|u| u.get("input_tokens"))),
                py_int(usage.and_then(|u| u.get("output_tokens"))),
            ));
        }

        if provider.provider_type == "gemini" {
            headers_set(&mut headers, "content-type", "application/json");
            let system_parts: Vec<String> = messages
                .iter()
                .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("system"))
                .map(|m| m.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string())
                .collect();
            let mut contents: Vec<Value> = Vec::new();
            for m in messages {
                let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
                if role == "system" {
                    continue;
                }
                let role = if role == "assistant" { "model" } else { "user" };
                contents.push(json!({
                    "role": role,
                    "parts": [{"text": m.get("content").and_then(|v| v.as_str()).unwrap_or("")}],
                }));
            }
            if contents.is_empty() {
                contents.push(json!({"role": "user", "parts": [{"text": "Hello"}]}));
            }
            let mut gen_cfg = Map::new();
            gen_cfg.insert("temperature".into(), json!(temperature));
            gen_cfg.insert("maxOutputTokens".into(), json!(max_tokens));
            if json_mode {
                gen_cfg.insert("responseMimeType".into(), json!("application/json"));
            }
            let mut body = Map::new();
            body.insert("contents".into(), Value::Array(contents));
            body.insert("generationConfig".into(), Value::Object(gen_cfg));
            if !system_parts.is_empty() {
                body.insert(
                    "systemInstruction".into(),
                    json!({"parts": [{"text": system_parts.join("\n\n")}]}),
                );
            }
            let base = provider.base_url.trim_end_matches('/');
            let url = format!("{base}/models/{model}:generateContent?key={}", provider.api_key);
            let data = self
                .post_json_value(&url, &headers, &Value::Object(body), timeout_s)
                .await?;
            let text: String = data
                .get("candidates")
                .and_then(|v| v.as_array())
                .and_then(|c| c.first())
                .and_then(|c| c.get("content"))
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
                .map(|parts| {
                    parts
                        .iter()
                        .map(|p| p.get("text").and_then(|v| v.as_str()).unwrap_or(""))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default()
                .trim()
                .to_string();
            let meta = data.get("usageMetadata");
            return Ok((
                text,
                py_int(meta.and_then(|m| m.get("promptTokenCount"))),
                py_int(meta.and_then(|m| m.get("candidatesTokenCount"))),
            ));
        }

        // Default: openai_compatible
        if !provider.api_key.is_empty() {
            headers_set(&mut headers, "Authorization", &format!("Bearer {}", provider.api_key));
        }
        headers_set(&mut headers, "Content-Type", "application/json");
        let mut body = Map::new();
        body.insert("model".into(), json!(model));
        body.insert("temperature".into(), json!(temperature));
        body.insert("max_tokens".into(), json!(max_tokens));
        body.insert("messages".into(), Value::Array(messages.to_vec()));
        if json_mode {
            body.insert("response_format".into(), json!({"type": "json_object"}));
        }
        let url = format!("{}/chat/completions", provider.base_url);
        let data = self
            .post_json_value(&url, &headers, &Value::Object(body), timeout_s)
            .await?;
        let text = data
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| GwError {
                py_type: "KeyError",
                message: "choices".to_string(),
                http_status: None,
                http_body: String::new(),
            })?
            .trim()
            .to_string();
        let usage = data.get("usage");
        Ok((
            text,
            py_int(usage.and_then(|u| u.get("prompt_tokens"))),
            py_int(usage.and_then(|u| u.get("completion_tokens"))),
        ))
    }

    pub async fn chat_completion(
        &self,
        tenant_id: &str,
        scene: &str,
        messages: &[Value],
        site_id: Option<&str>,
        json_mode: bool,
        temperature_override: Option<f64>,
        max_tokens_override: Option<i64>,
    ) -> Option<Value> {
        let (route, attempts) = self
            .resolver
            .resolve_chat_attempts(tenant_id, scene, site_id)
            .await;
        if !route.enabled || attempts.is_empty() {
            return None;
        }
        if !self
            .check_daily_budget(tenant_id, scene, route.daily_token_limit)
            .await
        {
            let (pid, pname) = match &route.primary_provider {
                Some(p) => (Some(p.id.as_str()), p.name.as_str()),
                None => (None, "budget"),
            };
            let model = route
                .primary_model
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            self.log_usage(
                tenant_id,
                site_id,
                scene,
                pid,
                pname,
                &model,
                0,
                0,
                0,
                "budget_blocked",
                Some("DAILY_TOKEN_LIMIT_EXCEEDED"),
            )
            .await;
            return None;
        }
        let temp = temperature_override.unwrap_or(route.temperature);
        let max_tok = max_tokens_override.unwrap_or(route.max_tokens);
        for att in &attempts {
            let provider = &att.provider;
            let model = &att.model;
            let is_fallback = att.is_fallback;
            let pid = if provider.id == "env" {
                None
            } else {
                Some(provider.id.as_str())
            };
            let max_tries = std::cmp::max(1, 1 + std::cmp::min(3, provider.max_retries));
            for attempt_idx in 0..max_tries {
                let start = Instant::now();
                let res = self
                    .call_chat_raw(
                        provider,
                        model,
                        messages,
                        temp,
                        max_tok,
                        std::cmp::min(route.timeout_ms, provider.timeout_ms),
                        json_mode,
                    )
                    .await;
                match res {
                    Ok((text, pt, ct)) => {
                        let latency_ms = start.elapsed().as_millis() as i64;
                        self.log_usage(
                            tenant_id,
                            site_id,
                            scene,
                            pid,
                            &provider.name,
                            model,
                            pt,
                            ct,
                            latency_ms,
                            if is_fallback { "fallback_ok" } else { "ok" },
                            None,
                        )
                        .await;
                        return Some(json!({
                            "text": text,
                            "model": model,
                            "providerName": provider.name,
                            "fallbackUsed": is_fallback,
                            "latencyMs": latency_ms,
                            "promptTokens": pt,
                            "completionTokens": ct,
                        }));
                    }
                    Err(err) => {
                        let latency_ms = start.elapsed().as_millis() as i64;
                        let is_last_try = attempt_idx >= max_tries - 1;
                        if is_last_try {
                            let ec = err.short(180);
                            self.log_usage(
                                tenant_id,
                                site_id,
                                scene,
                                pid,
                                &provider.name,
                                model,
                                0,
                                0,
                                latency_ms,
                                "error",
                                Some(&ec),
                            )
                            .await;
                        } else {
                            tokio::time::sleep(Duration::from_secs_f64(
                                0.4 * (attempt_idx as f64 + 1.0),
                            ))
                            .await;
                            continue;
                        }
                    }
                }
            }
        }
        None
    }

    pub async fn chat_completion_stream<F: FnMut(StreamEvent)>(
        &self,
        tenant_id: &str,
        scene: &str,
        messages: &[Value],
        site_id: Option<&str>,
        temperature_override: Option<f64>,
        max_tokens_override: Option<i64>,
        emit: &mut F,
    ) {
        let (route, attempts) = self
            .resolver
            .resolve_chat_attempts(tenant_id, scene, site_id)
            .await;
        if !route.enabled || attempts.is_empty() {
            return;
        }
        if !self
            .check_daily_budget(tenant_id, scene, route.daily_token_limit)
            .await
        {
            let (pid, pname) = match &route.primary_provider {
                Some(p) => (Some(p.id.as_str()), p.name.as_str()),
                None => (None, "budget"),
            };
            let model = route
                .primary_model
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            self.log_usage(
                tenant_id,
                site_id,
                scene,
                pid,
                pname,
                &model,
                0,
                0,
                0,
                "budget_blocked",
                Some("DAILY_TOKEN_LIMIT_EXCEEDED"),
            )
            .await;
            return;
        }
        let temp = temperature_override.unwrap_or(route.temperature);
        let max_tok = max_tokens_override.unwrap_or(route.max_tokens);

        for att in &attempts {
            let provider = &att.provider;
            let model = &att.model;
            let is_fallback = att.is_fallback;
            let pid = if provider.id == "env" {
                None
            } else {
                Some(provider.id.as_str())
            };
            let start = Instant::now();
            let timeout_s = ((std::cmp::min(route.timeout_ms, provider.timeout_ms) as f64)
                / 1000.0)
                .clamp(5.0, 90.0);
            if provider.provider_type == "openai_compatible" {
                let mut headers = provider.extra_headers.clone();
                if !provider.api_key.is_empty() {
                    headers_set(
                        &mut headers,
                        "Authorization",
                        &format!("Bearer {}", provider.api_key),
                    );
                }
                headers_set(&mut headers, "Content-Type", "application/json");
                let mut body = Map::new();
                body.insert("model".into(), json!(model));
                body.insert("temperature".into(), json!(temp));
                body.insert("max_tokens".into(), json!(max_tok));
                body.insert("messages".into(), Value::Array(messages.to_vec()));
                body.insert("stream".into(), json!(true));
                let url = format!("{}/chat/completions", provider.base_url);
                let mut emitted_any = false;
                let mut full_chunks: Vec<String> = Vec::new();
                let stream_res: Result<(), GwError> = async {
                    let resp = self
                        .http
                        .post(&url)
                        .headers(build_headers(&headers))
                        .timeout(Duration::from_secs_f64(timeout_s))
                        .json(&Value::Object(body))
                        .send()
                        .await
                        .map_err(GwError::from_reqwest)?;
                    let resp = ensure_success(resp, &url).await?;
                    let mut bytes_stream = resp.bytes_stream();
                    let mut buf: Vec<u8> = Vec::new();
                    let mut done = false;
                    while !done {
                        let chunk = match bytes_stream.next().await {
                            Some(Ok(c)) => c,
                            Some(Err(e)) => return Err(GwError::from_reqwest(e)),
                            None => break,
                        };
                        buf.extend_from_slice(&chunk);
                        loop {
                            let Some(pos) = buf.iter().position(|&b| b == b'\n') else {
                                break;
                            };
                            let mut line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                            line_bytes.pop();
                            if line_bytes.last() == Some(&b'\r') {
                                line_bytes.pop();
                            }
                            if process_sse_line(
                                &line_bytes,
                                &mut emitted_any,
                                &mut full_chunks,
                                emit,
                            ) {
                                done = true;
                                break;
                            }
                        }
                    }
                    if !done && !buf.is_empty() {
                        process_sse_line(&buf, &mut emitted_any, &mut full_chunks, emit);
                    }
                    Ok(())
                }
                .await;

                match stream_res {
                    Ok(()) => {
                        if emitted_any {
                            let full_text = full_chunks.concat();
                            let latency_ms = start.elapsed().as_millis() as i64;
                            let est_ct =
                                std::cmp::max(1, (full_text.chars().count() as i64) / 2);
                            self.log_usage(
                                tenant_id,
                                site_id,
                                scene,
                                pid,
                                &provider.name,
                                model,
                                0,
                                est_ct,
                                latency_ms,
                                if is_fallback { "fallback_ok" } else { "ok" },
                                None,
                            )
                            .await;
                            emit(StreamEvent::Meta(json!({
                                "text": full_text,
                                "model": model,
                                "providerName": provider.name,
                                "fallbackUsed": is_fallback,
                                "latencyMs": latency_ms,
                            })));
                            return;
                        }
                    }
                    Err(err) => {
                        let latency_ms = start.elapsed().as_millis() as i64;
                        let ec = err.short(180);
                        self.log_usage(
                            tenant_id,
                            site_id,
                            scene,
                            pid,
                            &provider.name,
                            model,
                            0,
                            0,
                            latency_ms,
                            "error",
                            Some(&ec),
                        )
                        .await;
                        if emitted_any {
                            let full_text = full_chunks.concat();
                            emit(StreamEvent::Meta(json!({
                                "text": full_text,
                                "model": model,
                                "providerName": provider.name,
                                "fallbackUsed": is_fallback,
                                "latencyMs": latency_ms,
                            })));
                            return;
                        }
                        continue;
                    }
                }
            } else {
                match self
                    .call_chat_raw(
                        provider,
                        model,
                        messages,
                        temp,
                        max_tok,
                        std::cmp::min(route.timeout_ms, provider.timeout_ms),
                        false,
                    )
                    .await
                {
                    Ok((text, pt, ct)) => {
                        if !text.is_empty() {
                            let chars: Vec<char> = text.chars().collect();
                            for chunk in chars.chunks(12) {
                                let s: String = chunk.iter().collect();
                                emit(StreamEvent::Delta(s));
                                tokio::time::sleep(Duration::from_millis(14)).await;
                            }
                            let latency_ms = start.elapsed().as_millis() as i64;
                            self.log_usage(
                                tenant_id,
                                site_id,
                                scene,
                                pid,
                                &provider.name,
                                model,
                                pt,
                                ct,
                                latency_ms,
                                if is_fallback { "fallback_ok" } else { "ok" },
                                None,
                            )
                            .await;
                            emit(StreamEvent::Meta(json!({
                                "text": text,
                                "model": model,
                                "providerName": provider.name,
                                "fallbackUsed": is_fallback,
                                "latencyMs": latency_ms,
                            })));
                            return;
                        }
                    }
                    Err(err) => {
                        let latency_ms = start.elapsed().as_millis() as i64;
                        let ec = err.short(180);
                        self.log_usage(
                            tenant_id,
                            site_id,
                            scene,
                            pid,
                            &provider.name,
                            model,
                            0,
                            0,
                            latency_ms,
                            "error",
                            Some(&ec),
                        )
                        .await;
                        continue;
                    }
                }
            }
        }
    }

    pub async fn call_embedding_raw(
        &self,
        provider: &ProviderConfig,
        model: &str,
        texts: &[String],
        timeout_ms: i64,
    ) -> Result<(Vec<Vec<f64>>, i64, i64), GwError> {
        let timeout_s = (timeout_ms as f64 / 1000.0).clamp(5.0, 60.0);
        let mut headers = provider.extra_headers.clone();
        let mut vectors: Vec<Vec<f64>> = Vec::new();
        let mut prompt_tokens: i64 = 0;
        let mut orig_dim: i64 = 0;

        if provider.provider_type == "anthropic" {
            return Err(GwError {
                py_type: "ValueError",
                message: "Anthropic 原生协议暂不提供 Embeddings 向量接口，请选用 OpenAI 兼容或 Gemini 向量化模型"
                    .to_string(),
                http_status: None,
                http_body: String::new(),
            });
        }

        if provider.provider_type == "gemini" {
            headers_set(&mut headers, "content-type", "application/json");
            for t in texts {
                let url = format!(
                    "{}/models/{}:embedContent?key={}",
                    provider.base_url, model, provider.api_key
                );
                let body = json!({
                    "model": format!("models/{model}"),
                    "content": {"parts": [{"text": t}]},
                    "outputDimensionality": 1536,
                });
                let data = self
                    .post_json_value(&url, &headers, &body, timeout_s)
                    .await?;
                let raw_vec: Vec<f64> = data
                    .get("embedding")
                    .and_then(|e| e.get("values"))
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().map(|x| py_float(Some(x))).collect())
                    .unwrap_or_default();
                let (norm_vec, od) = normalize_embedding_1536(&raw_vec);
                orig_dim = od as i64;
                vectors.push(norm_vec);
            }
            return Ok((vectors, orig_dim, prompt_tokens));
        }

        // openai_compatible (OpenAI / DashScope / Ollama / SiliconFlow ...)
        if !provider.api_key.is_empty() {
            headers_set(
                &mut headers,
                "Authorization",
                &format!("Bearer {}", provider.api_key),
            );
        }
        headers_set(&mut headers, "Content-Type", "application/json");
        let model_lower = model.to_lowercase();
        let wants_dims = ["text-embedding-3", "text-embedding-v3", "text-embedding-v4", "embedding-3"]
            .iter()
            .any(|k| model_lower.contains(k));
        let url = format!("{}/embeddings", provider.base_url);
        for sub in texts.chunks(10) {
            let mut payload = Map::new();
            payload.insert("model".into(), json!(model));
            payload.insert("input".into(), json!(sub));
            if wants_dims {
                payload.insert("dimensions".into(), json!(1536));
            }
            let mut resp = self
                .post_json(&url, &headers, &Value::Object(payload.clone()), timeout_s)
                .await?;
            if resp.status().as_u16() == 400 && payload.contains_key("dimensions") {
                payload.remove("dimensions");
                resp = self
                    .post_json(&url, &headers, &Value::Object(payload), timeout_s)
                    .await?;
            }
            let resp = ensure_success(resp, &url).await?;
            let data = json_body(resp).await?;
            let mut items: Vec<Value> = data
                .get("data")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            items.sort_by_key(|x| {
                x.get("index")
                    .map(|v| py_int(Some(v)))
                    .unwrap_or(0)
            });
            for item in &items {
                let raw_vec: Vec<f64> = item
                    .get("embedding")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().map(|x| py_float(Some(x))).collect())
                    .unwrap_or_default();
                let (norm_vec, od) = normalize_embedding_1536(&raw_vec);
                orig_dim = od as i64;
                vectors.push(norm_vec);
            }
            prompt_tokens += py_int(
                data.get("usage")
                    .and_then(|u| u.get("prompt_tokens")),
            );
        }
        Ok((vectors, orig_dim, prompt_tokens))
    }

    pub async fn embed_texts(
        &self,
        tenant_id: &str,
        texts: &[String],
        site_id: Option<&str>,
    ) -> Option<Value> {
        if texts.is_empty() {
            return Some(json!({"vectors": [], "model": null, "origDim": 0}));
        }
        let route = self.resolver.resolve_route(tenant_id, "embedding", site_id).await;
        if !route.enabled {
            return None;
        }
        let mut attempts: Vec<Attempt> = Vec::new();
        if RuntimeResolver::is_provider_callable(route.primary_provider.as_ref())
            && truthy_opt(&route.primary_model)
        {
            attempts.push(Attempt {
                provider: route.primary_provider.clone().unwrap(),
                model: route.primary_model.clone().unwrap(),
                is_fallback: false,
            });
        }
        if RuntimeResolver::is_provider_callable(route.fallback_provider.as_ref())
            && truthy_opt(&route.fallback_model)
        {
            attempts.push(Attempt {
                provider: route.fallback_provider.clone().unwrap(),
                model: route.fallback_model.clone().unwrap(),
                is_fallback: true,
            });
        }
        if attempts.is_empty() {
            return None;
        }
        for att in &attempts {
            let start = Instant::now();
            let res = self
                .call_embedding_raw(
                    &att.provider,
                    &att.model,
                    texts,
                    std::cmp::min(route.timeout_ms, att.provider.timeout_ms),
                )
                .await;
            match res {
                Ok((vectors, orig_dim, prompt_tokens)) => {
                    let latency_ms = start.elapsed().as_millis() as i64;
                    self.log_usage(
                        tenant_id,
                        site_id,
                        "embedding",
                        Some(&att.provider.id),
                        &att.provider.name,
                        &att.model,
                        prompt_tokens,
                        0,
                        latency_ms,
                        if att.is_fallback { "fallback_ok" } else { "ok" },
                        None,
                    )
                    .await;
                    return Some(json!({
                        "vectors": vectors,
                        "model": format!("{}:{}", att.provider.name, att.model),
                        "rawModel": att.model,
                        "origDim": orig_dim,
                        "latencyMs": latency_ms,
                    }));
                }
                Err(err) => {
                    let latency_ms = start.elapsed().as_millis() as i64;
                    let ec = err.short(180);
                    self.log_usage(
                        tenant_id,
                        site_id,
                        "embedding",
                        Some(&att.provider.id),
                        &att.provider.name,
                        &att.model,
                        0,
                        0,
                        latency_ms,
                        "error",
                        Some(&ec),
                    )
                    .await;
                    continue;
                }
            }
        }
        None
    }

    pub async fn test_embedding(
        &self,
        tenant_id: &str,
        provider_id: Option<&str>,
        model: Option<&str>,
        site_id: Option<&str>,
    ) -> Value {
        self.resolver.invalidate(Some(tenant_id));
        let probe_texts = vec!["知识库语义切片与向量检索连通性验证".to_string()];
        let (eff_pid, eff_model): (String, String);
        let pid_opt = provider_id.filter(|s| !s.is_empty());
        let model_opt = model.filter(|s| !s.is_empty());
        if let (Some(pid), Some(m)) = (pid_opt, model_opt) {
            eff_pid = pid.to_string();
            eff_model = m.to_string();
        } else {
            let runtime = self
                .resolver
                .get_active_embedding_runtime(tenant_id, site_id)
                .await;
            if runtime.get("configured").and_then(|v| v.as_bool()) != Some(true) {
                return json!({"ok": false, "configured": false, "error": "尚未配置向量化模型"});
            }
            eff_pid = runtime
                .get("providerId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            eff_model = runtime
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
        }
        let Some(provider) = self.resolver.get_provider(tenant_id, &eff_pid).await else {
            return json!({"ok": false, "error": "未找到对应的 AI 供应商配置"});
        };
        let start = Instant::now();
        match self
            .call_embedding_raw(
                &provider,
                &eff_model,
                &probe_texts,
                std::cmp::min(20000, provider.timeout_ms),
            )
            .await
        {
            Ok((vectors, orig_dim, _pt)) => {
                let latency_ms = start.elapsed().as_millis() as i64;
                if vectors.is_empty() || vectors[0].len() != 1536 {
                    return json!({
                        "ok": false,
                        "latencyMs": latency_ms,
                        "error": "接口未返回有效的嵌入向量数据",
                    });
                }
                json!({
                    "ok": true,
                    "latencyMs": latency_ms,
                    "providerId": provider.id,
                    "providerName": provider.name,
                    "model": eff_model,
                    "fullModel": format!("{}:{}", provider.name, eff_model),
                    "origDim": orig_dim,
                    "normalizedDim": vectors[0].len(),
                })
            }
            Err(err) => {
                let latency_ms = start.elapsed().as_millis() as i64;
                if let Some(msg) = err.test_embedding_http_error() {
                    json!({"ok": false, "latencyMs": latency_ms, "error": msg})
                } else {
                    json!({"ok": false, "latencyMs": latency_ms, "error": err.short(240)})
                }
            }
        }
    }

    async fn fetch_models_inner(
        &self,
        provider: &ProviderConfig,
        headers: &mut Vec<(String, String)>,
    ) -> Result<Vec<Value>, GwError> {
        if provider.provider_type == "gemini" {
            let url = format!("{}/models?key={}", provider.base_url, provider.api_key);
            let data = self.get_json(&url, headers, 12.0).await?;
            let raw = data
                .get("models")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut models: Vec<Value> = Vec::new();
            for m in &raw {
                let name = match m.get("name") {
                    Some(v) => py_str_value(Some(v), ""),
                    None => String::new(),
                };
                let mid = name.replace("models/", "");
                if mid.is_empty() {
                    continue;
                }
                let caps = if mid.to_lowercase().contains("embed") {
                    json!(["embedding"])
                } else {
                    json!(["chat"])
                };
                let label = match m.get("displayName") {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    _ => mid.clone(),
                };
                models.push(json!({"id": mid, "label": label, "capabilities": caps}));
            }
            models.truncate(80);
            return Ok(models);
        }
        if provider.provider_type == "anthropic" {
            headers_set(headers, "x-api-key", &provider.api_key);
            headers_setdefault(headers, "anthropic-version", "2023-06-01");
            let url = if provider.base_url.ends_with("/v1") {
                format!("{}/models", provider.base_url)
            } else {
                format!("{}/v1/models", provider.base_url)
            };
            let data = self.get_json(&url, headers, 12.0).await?;
            let raw = data
                .get("data")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut models: Vec<Value> = Vec::new();
            for m in &raw {
                let Some(id_val) = m.get("id").filter(|v| is_py_truthy(v)) else {
                    continue;
                };
                let id = py_str_value(Some(id_val), "");
                let label = match m.get("display_name") {
                    Some(v) if is_py_truthy(v) => py_str_value(Some(v), ""),
                    _ => id.clone(),
                };
                models.push(json!({"id": id, "label": label, "capabilities": ["chat"]}));
            }
            models.truncate(80);
            return Ok(models);
        }
        // openai_compatible
        if !provider.api_key.is_empty() {
            headers_set(
                headers,
                "Authorization",
                &format!("Bearer {}", provider.api_key),
            );
        }
        let url = format!("{}/models", provider.base_url);
        let data = self.get_json(&url, headers, 12.0).await?;
        let raw = data
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut models: Vec<Value> = Vec::new();
        for m in &raw {
            let mid = match m.get("id") {
                Some(v) => py_str_value(Some(v), ""),
                None => String::new(),
            };
            if mid.is_empty() {
                continue;
            }
            let low = mid.to_lowercase();
            let caps = if low.contains("rerank") {
                json!(["rerank"])
            } else if low.contains("embed") || low.contains("bge-") {
                json!(["embedding"])
            } else {
                json!(["chat"])
            };
            models.push(json!({"id": mid, "label": mid, "capabilities": caps}));
        }
        models.sort_by(|a, b| {
            let ai = a.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let bi = b.get("id").and_then(|v| v.as_str()).unwrap_or("");
            ai.cmp(bi)
        });
        models.truncate(120);
        Ok(models)
    }

    pub async fn fetch_models(&self, tenant_id: &str, provider_id: &str) -> Value {
        self.resolver.invalidate(Some(tenant_id));
        let Some(provider) = self.resolver.get_provider(tenant_id, provider_id).await else {
            return json!({"ok": false, "models": [], "error": "Provider not found"});
        };
        let mut headers = provider.extra_headers.clone();
        match self.fetch_models_inner(&provider, &mut headers).await {
            Ok(models) => json!({"ok": true, "models": models}),
            Err(err) => json!({"ok": false, "models": [], "error": err.short(260)}),
        }
    }

    pub async fn rerank(
        &self,
        tenant_id: &str,
        query: &str,
        documents: &[String],
        top_n: i64,
        site_id: Option<&str>,
    ) -> Option<Vec<(i64, f64)>> {
        if documents.is_empty() {
            return None;
        }
        let route = self.resolver.resolve_route(tenant_id, "rerank", site_id).await;
        if !route.enabled {
            return None;
        }
        let provider = route.primary_provider.clone()?;
        let model = route.primary_model.clone().filter(|s| !s.is_empty())?;
        let start = Instant::now();
        let result: Result<Vec<(i64, f64)>, GwError> = async {
            let mut headers = provider.extra_headers.clone();
            if !provider.api_key.is_empty() {
                headers_set(
                    &mut headers,
                    "Authorization",
                    &format!("Bearer {}", provider.api_key),
                );
            }
            headers_set(&mut headers, "Content-Type", "application/json");
            let url = format!("{}/rerank", provider.base_url);
            let body = json!({
                "model": model,
                "query": query,
                "documents": documents,
                "top_n": top_n,
            });
            let timeout_s = (route.timeout_ms as f64 / 1000.0).max(4.0);
            let data = self.post_json_value(&url, &headers, &body, timeout_s).await?;
            let results = data
                .get("results")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut ranked: Vec<(i64, f64)> = Vec::new();
            for item in &results {
                let Some(obj) = item.as_object() else { continue };
                let Some(idx_val) = obj.get("index") else {
                    continue;
                };
                let idx = py_int(Some(idx_val));
                let score_val = obj
                    .get("relevance_score")
                    .or_else(|| obj.get("score"));
                let score = match score_val {
                    Some(v) => py_float(Some(v)),
                    None => 0.5,
                };
                ranked.push((idx, score));
            }
            Ok(ranked)
        }
        .await;
        match result {
            Ok(ranked) => {
                let latency_ms = start.elapsed().as_millis() as i64;
                self.log_usage(
                    tenant_id,
                    site_id,
                    "rerank",
                    Some(&provider.id),
                    &provider.name,
                    &model,
                    0,
                    0,
                    latency_ms,
                    "ok",
                    None,
                )
                .await;
                Some(ranked)
            }
            Err(err) => {
                let latency_ms = start.elapsed().as_millis() as i64;
                let ec = err.short(180);
                self.log_usage(
                    tenant_id,
                    site_id,
                    "rerank",
                    Some(&provider.id),
                    &provider.name,
                    &model,
                    0,
                    0,
                    latency_ms,
                    "error",
                    Some(&ec),
                )
                .await;
                None
            }
        }
    }

    pub async fn test_provider(
        &self,
        tenant_id: &str,
        provider_id: &str,
        test_model: Option<&str>,
    ) -> Value {
        self.resolver.invalidate(Some(tenant_id));
        let Some(provider) = self.resolver.get_provider(tenant_id, provider_id).await else {
            return json!({"ok": false, "error": "Provider not found"});
        };
        let start = Instant::now();
        let test_model = test_model.unwrap_or("");
        if !test_model.is_empty() {
            let model_meta = provider.models.iter().find(|m| {
                m.as_object()
                    .map(|o| match o.get("id") {
                        Some(v) => py_str_value(Some(v), "").trim() == test_model,
                        None => false,
                    })
                    .unwrap_or(false)
            });
            let caps: Vec<String> = model_meta
                .and_then(|m| m.as_object())
                .and_then(|o| o.get("capabilities"))
                .and_then(|c| c.as_array())
                .map(|arr| arr.iter().map(|x| js_string(Some(x))).collect())
                .unwrap_or_default();
            let has = |c: &str| caps.iter().any(|x| x == c);
            let low = test_model.to_lowercase();
            let is_embed_only = (has("embedding") && !has("chat"))
                || (caps.is_empty() && (low.contains("embed") || low.contains("bge-")));
            if is_embed_only {
                let res = self
                    .call_embedding_raw(
                        &provider,
                        test_model,
                        &["Embedding connectivity check".to_string()],
                        std::cmp::min(15000, provider.timeout_ms),
                    )
                    .await;
                let latency_ms = start.elapsed().as_millis() as i64;
                return match res {
                    Ok((vectors, orig_dim, pt)) => json!({
                        "ok": !vectors.is_empty() && vectors[0].len() == 1536,
                        "latencyMs": latency_ms,
                        "sample": format!("向量输出正常（原始 {orig_dim} 维 → 标准 1536 维）"),
                        "tokens": pt,
                    }),
                    Err(err) => {
                        json!({"ok": false, "latencyMs": latency_ms, "error": err.short(260)})
                    }
                };
            }
            let res = self
                .call_chat_raw(
                    &provider,
                    test_model,
                    &[json!({"role": "user", "content": "Reply with OK."})],
                    0.0,
                    16,
                    std::cmp::min(15000, provider.timeout_ms),
                    false,
                )
                .await;
            let latency_ms = start.elapsed().as_millis() as i64;
            return match res {
                Ok((text, pt, ct)) => json!({
                    "ok": true,
                    "latencyMs": latency_ms,
                    "sample": truncate_chars(&text, 80),
                    "tokens": pt + ct,
                }),
                Err(err) => {
                    json!({"ok": false, "latencyMs": latency_ms, "error": err.short(260)})
                }
            };
        }
        let models = self.fetch_models(tenant_id, provider_id).await;
        let latency_ms = start.elapsed().as_millis() as i64;
        if models.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            let count = models
                .get("models")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            json!({
                "ok": true,
                "latencyMs": latency_ms,
                "modelCount": count,
                "sample": format!("成功连通并发现 {count} 个模型"),
            })
        } else {
            let err = models
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Probe failed");
            json!({"ok": false, "latencyMs": latency_ms, "error": err})
        }
    }
}

fn is_py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(_) => true,
    }
}

fn process_sse_line<F: FnMut(StreamEvent)>(
    line_bytes: &[u8],
    emitted_any: &mut bool,
    full_chunks: &mut Vec<String>,
    emit: &mut F,
) -> bool {
    let line = String::from_utf8_lossy(line_bytes);
    if line.is_empty() || !line.starts_with("data:") {
        return false;
    }
    let payload = line[5..].trim().to_string();
    if payload == "[DONE]" {
        return true;
    }
    let Ok(obj) = serde_json::from_str::<Value>(&payload) else {
        return false;
    };
    let choices = match obj.get("choices").and_then(|v| v.as_array()) {
        Some(a) if !a.is_empty() => a,
        _ => return false,
    };
    let piece = choices[0]
        .get("delta")
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("");
    if !piece.is_empty() {
        *emitted_any = true;
        full_chunks.push(piece.to_string());
        emit(StreamEvent::Delta(piece.to_string()));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_small_vector_pads_and_units() {
        let (v, orig) = normalize_embedding_1536(&[3.0, 4.0]);
        assert_eq!(orig, 2);
        assert_eq!(v.len(), 1536);
        assert!((v[0] - 0.6).abs() < 1e-12);
        assert!((v[1] - 0.8).abs() < 1e-12);
        assert!(v[2..].iter().all(|x| *x == 0.0));
    }

    #[test]
    fn normalize_large_vector_truncates_and_units() {
        let input = vec![1.0; 1600];
        let (v, orig) = normalize_embedding_1536(&input);
        assert_eq!(orig, 1600);
        assert_eq!(v.len(), 1536);
        let expected = 1.0 / (1536.0_f64).sqrt();
        assert!((v[0] - expected).abs() < 1e-12);
    }

    #[test]
    fn normalize_exact_and_empty() {
        let (v, orig) = normalize_embedding_1536(&[0.5; 1536]);
        assert_eq!(orig, 1536);
        assert_eq!(v.len(), 1536);
        assert_eq!(v[0], 0.5);
        let (v2, orig2) = normalize_embedding_1536(&[]);
        assert!(v2.is_empty() && orig2 == 0);
        let (v3, orig3) = normalize_embedding_1536(&[0.0, 0.0]);
        assert_eq!(orig3, 2);
        assert_eq!(v3.len(), 1536);
        assert!(v3.iter().all(|x| *x == 0.0));
    }

    #[test]
    fn provider_callable_rules() {
        let base = ProviderConfig {
            id: "1".into(),
            name: "p".into(),
            provider_type: "anthropic".into(),
            base_url: "https://x".into(),
            api_key: "".into(),
            extra_headers: vec![],
            timeout_ms: 20000,
            max_retries: 1,
            enabled: true,
            models: vec![],
            health_status: "untested".into(),
        };
        assert!(!RuntimeResolver::is_provider_callable(Some(&base)));
        let with_key = ProviderConfig {
            api_key: "k".into(),
            ..base.clone()
        };
        assert!(RuntimeResolver::is_provider_callable(Some(&with_key)));
        let openai_nokey = ProviderConfig {
            provider_type: "openai_compatible".into(),
            ..base.clone()
        };
        assert!(RuntimeResolver::is_provider_callable(Some(&openai_nokey)));
        let disabled = ProviderConfig {
            enabled: false,
            ..with_key.clone()
        };
        assert!(!RuntimeResolver::is_provider_callable(Some(&disabled)));
        let empty_url = ProviderConfig {
            base_url: "".into(),
            ..with_key
        };
        assert!(!RuntimeResolver::is_provider_callable(Some(&empty_url)));
        assert!(!RuntimeResolver::is_provider_callable(None));
    }
}
