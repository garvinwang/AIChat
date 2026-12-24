//! Port of apps/api/src/lib/site-origin.ts.

use axum::http::HeaderMap;
use url::Url;

#[derive(Debug, Clone, Default)]
pub struct RequestInfo {
    pub origin: Option<String>,
    pub referer: Option<String>,
    pub host: Option<String>,
    pub x_forwarded_host: Option<String>,
    pub x_forwarded_for: Option<String>,
    pub remote_ip: Option<String>,
}

impl RequestInfo {
    pub fn from_headers(headers: &HeaderMap, remote_ip: Option<String>) -> Self {
        let get = |name: &str| -> Option<String> {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
        };
        Self {
            origin: get("origin"),
            referer: get("referer"),
            host: get("host"),
            x_forwarded_host: get("x-forwarded-host"),
            x_forwarded_for: get("x-forwarded-for"),
            remote_ip,
        }
    }

    /// Mirrors WidgetController.extractClientIp(req).
    pub fn client_ip(&self) -> String {
        if let Some(xff) = &self.x_forwarded_for {
            if !xff.trim().is_empty() {
                return xff.split(',').next().unwrap_or("").trim().to_string();
            }
        }
        match &self.remote_ip {
            Some(ip) if !ip.is_empty() => ip.clone(),
            _ => "unknown".to_string(),
        }
    }
}

pub fn normalize_allowed_domain_entry(raw: &str) -> String {
    let mut s = raw.trim().to_lowercase();
    if s.is_empty() {
        return String::new();
    }
    if s == "*" {
        return "*".to_string();
    }
    if s.starts_with("http://") {
        s = s[7..].to_string();
    } else if s.starts_with("https://") {
        s = s[8..].to_string();
    }
    // split('/')[0].split('?')[0].split('#')[0]
    if let Some(i) = s.find(|c| c == '/' || c == '?' || c == '#') {
        s = s[..i].to_string();
    }
    s = s.trim().to_string();
    while s.ends_with('.') {
        s.pop();
    }
    if let Some(stripped) = s.strip_suffix(":80") {
        s = stripped.to_string();
    } else if let Some(stripped) = s.strip_suffix(":443") {
        s = stripped.to_string();
    }
    s
}

pub fn normalize_allowed_domains_list(raw_list: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw_list {
        let clean = normalize_allowed_domain_entry(item);
        if !clean.is_empty() && !out.contains(&clean) {
            out.push(clean);
        }
    }
    out
}

pub struct OriginInfo {
    pub raw_origin: Option<String>,
    pub is_null_origin: bool,
    pub host: String,
    pub hostname: String,
    pub origin_url: Option<String>,
}

pub fn extract_request_origin_info(req: &RequestInfo) -> OriginInfo {
    let origin_header = req.origin.clone().unwrap_or_default().trim().to_string();
    let referer_header = req.referer.clone().unwrap_or_default().trim().to_string();
    let is_null_origin = origin_header == "null" && referer_header.is_empty();
    let candidate = if !origin_header.is_empty() && origin_header != "null" {
        origin_header.clone()
    } else {
        referer_header.clone()
    };

    if candidate.is_empty() {
        return OriginInfo {
            raw_origin: None,
            is_null_origin,
            host: String::new(),
            hostname: String::new(),
            origin_url: None,
        };
    }

    match Url::parse(&candidate) {
        Ok(parsed) => {
            let hostname = parsed.host_str().unwrap_or("").to_lowercase();
            let host_port = match parsed.port() {
                Some(p) => format!("{hostname}:{p}"),
                None => hostname.clone(),
            };
            OriginInfo {
                raw_origin: Some(candidate),
                origin_url: Some(format!("{}://{}", parsed.scheme(), host_port)),
                is_null_origin: false,
                host: host_port,
                hostname,
            }
        }
        Err(_) => OriginInfo {
            raw_origin: Some(candidate),
            is_null_origin: false,
            host: String::new(),
            hostname: String::new(),
            origin_url: None,
        },
    }
}

pub fn matches_domain_rule(req_host: &str, req_hostname: &str, rule_raw: &str) -> bool {
    let rule = normalize_allowed_domain_entry(rule_raw);
    if rule.is_empty() {
        return false;
    }
    if rule == "*" {
        return true;
    }
    if let Some(rest) = rule.strip_prefix("*.") {
        let has_port = rest.contains(':');
        if has_port {
            return req_host.ends_with(&format!(".{rest}"));
        }
        return req_hostname.ends_with(&format!(".{rest}")) && req_hostname.len() > rest.len() + 1;
    }
    if rule.contains(':') {
        return req_host == rule;
    }
    req_hostname == rule
}

pub struct OriginCheck {
    pub allowed: bool,
    pub origin_host: String,
    pub origin_url: Option<String>,
    pub reason: Option<String>,
}

pub fn check_origin_allowed(
    req: &RequestInfo,
    allowed_domains: &[String],
    extra_allowed_hosts: &[String],
) -> OriginCheck {
    let cleaned_rules = normalize_allowed_domains_list(allowed_domains);
    let info = extract_request_origin_info(req);

    if info.is_null_origin {
        if cleaned_rules.is_empty() || cleaned_rules.iter().any(|r| r == "*") {
            return OriginCheck {
                allowed: true,
                origin_host: "null".to_string(),
                origin_url: None,
                reason: None,
            };
        }
        return OriginCheck {
            allowed: false,
            origin_host: "null".to_string(),
            origin_url: None,
            reason: Some("NULL_ORIGIN_NOT_ALLOWED".to_string()),
        };
    }

    let Some(raw_origin) = info.raw_origin.clone() else {
        return OriginCheck {
            allowed: true,
            origin_host: String::new(),
            origin_url: None,
            reason: None,
        };
    };

    if info.hostname.is_empty() {
        return OriginCheck {
            allowed: false,
            origin_host: raw_origin,
            origin_url: None,
            reason: Some("INVALID_ORIGIN".to_string()),
        };
    }

    if cleaned_rules.is_empty() {
        return OriginCheck {
            allowed: true,
            origin_host: info.host.clone(),
            origin_url: info.origin_url.clone(),
            reason: None,
        };
    }

    let request_host_header = req
        .x_forwarded_host
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(req.host.as_deref())
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();

    let mut implicit_allow: Vec<String> = Vec::new();
    if !request_host_header.is_empty() {
        implicit_allow.push(request_host_header);
    }
    for h in extra_allowed_hosts {
        if !h.is_empty() {
            implicit_allow.push(h.clone());
        }
    }

    for h in &implicit_allow {
        if matches_domain_rule(&info.host, &info.hostname, h) {
            return OriginCheck {
                allowed: true,
                origin_host: info.host.clone(),
                origin_url: info.origin_url.clone(),
                reason: None,
            };
        }
    }
    for rule in &cleaned_rules {
        if matches_domain_rule(&info.host, &info.hostname, rule) {
            return OriginCheck {
                allowed: true,
                origin_host: info.host.clone(),
                origin_url: info.origin_url.clone(),
                reason: None,
            };
        }
    }

    OriginCheck {
        allowed: false,
        origin_host: info.host.clone(),
        origin_url: info.origin_url.clone(),
        reason: Some("ORIGIN_NOT_ALLOWED".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_domain_entries() {
        assert_eq!(normalize_allowed_domain_entry("https://App.Example.com/pricing"), "app.example.com");
        assert_eq!(normalize_allowed_domain_entry("example.com:443"), "example.com");
        assert_eq!(normalize_allowed_domain_entry("*.example.com"), "*.example.com");
        assert_eq!(normalize_allowed_domain_entry("127.0.0.1:8788"), "127.0.0.1:8788");
        assert_eq!(normalize_allowed_domain_entry("*"), "*");
    }

    #[test]
    fn wildcard_and_port_rules() {
        assert!(matches_domain_rule("a.example.com", "a.example.com", "*.example.com"));
        assert!(!matches_domain_rule("example.com", "example.com", "*.example.com"));
        assert!(matches_domain_rule("127.0.0.1:8788", "127.0.0.1", "127.0.0.1:8788"));
        assert!(matches_domain_rule("app.example.com", "app.example.com", "example.com") == false);
    }
}
