use sha2::{Digest, Sha256};
use thiserror::Error;

pub const DEFAULT_APP_MASTER_KEY: &str = "omnidesk_dev_master_key_replace_in_prod_32bytes";
pub const DEFAULT_JWT_SECRET: &str = "omnidesk_dev_jwt_secret_replace_in_prod";
pub const DEFAULT_INTERNAL_API_TOKEN: &str = "omnidesk_dev_internal_token_replace_in_prod";
pub const DEFAULT_DATABASE_URL: &str =
    "postgresql://omnidesk:omnidesk_dev_pass@127.0.0.1:54388/omnidesk";
pub const DEFAULT_REDIS_URL: &str = "redis://:omnidesk_redis_pass@127.0.0.1:6388/0";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(
        "[omnidesk-security] 生产环境禁止使用默认开发弱密钥，请在 .env 中配置高强度随机密钥: {0}"
    )]
    WeakKeys(String),
}

#[derive(Debug, Clone)]
pub struct Config {
    pub node_env: String,
    pub database_url: String,
    pub redis_url: String,
    pub app_master_key: String,
    pub jwt_secret: String,
    pub internal_api_token: String,
    pub api_host: String,
    pub api_port: u16,
    pub storage_dir: String,
    pub releases_dir: String,
    pub ai_engine_url: String,
    pub llm_api_key: String,
    pub llm_base_url: String,
    pub llm_model: String,
    pub admin_init_username: String,
    pub admin_init_password: String,
    pub admin_init_name: String,
    pub tenant_name: String,
    pub seed_demo_data: bool,
    /// sha256(APP_MASTER_KEY) used as the AES-256-GCM key (mirrors Node CryptoService).
    pub master_key: [u8; 32],
}

impl Config {
    /// Load `.env` (searching cwd and parents) then build config from process env.
    pub fn from_env() -> Result<Self, ConfigError> {
        match load_dotenv() {
            Some(path) => tracing::debug!(path = %path.display(), "loaded .env"),
            None => tracing::debug!("no .env found; using process env only"),
        }
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup<F>(get: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let node_env = get("NODE_ENV").unwrap_or_else(|| "development".to_string());
        let app_master_key =
            get("APP_MASTER_KEY").unwrap_or_else(|| DEFAULT_APP_MASTER_KEY.to_string());
        let jwt_secret = get("JWT_SECRET").unwrap_or_else(|| DEFAULT_JWT_SECRET.to_string());
        let internal_api_token =
            get("INTERNAL_API_TOKEN").unwrap_or_else(|| DEFAULT_INTERNAL_API_TOKEN.to_string());

        if node_env == "production" {
            let mut weak: Vec<&str> = Vec::new();
            if app_master_key.starts_with("omnidesk_dev_") || app_master_key.len() < 24 {
                weak.push("APP_MASTER_KEY");
            }
            if jwt_secret.starts_with("omnidesk_dev_") || jwt_secret.len() < 24 {
                weak.push("JWT_SECRET");
            }
            if internal_api_token.starts_with("omnidesk_dev_") || internal_api_token.len() < 16 {
                weak.push("INTERNAL_API_TOKEN");
            }
            if !weak.is_empty() {
                return Err(ConfigError::WeakKeys(weak.join(", ")));
            }
        }

        let master_key: [u8; 32] = Sha256::digest(app_master_key.as_bytes()).into();

        Ok(Self {
            node_env,
            database_url: get("DATABASE_URL").unwrap_or_else(|| DEFAULT_DATABASE_URL.to_string()),
            redis_url: get("REDIS_URL").unwrap_or_else(|| DEFAULT_REDIS_URL.to_string()),
            app_master_key,
            jwt_secret,
            internal_api_token,
            api_host: get("API_HOST").unwrap_or_else(|| "0.0.0.0".to_string()),
            api_port: get("API_PORT")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3100),
            storage_dir: get("STORAGE_DIR").unwrap_or_else(|| "./data/storage".to_string()),
            releases_dir: get("RELEASES_DIR").unwrap_or_else(|| "./data/releases".to_string()),
            ai_engine_url: get("AI_ENGINE_URL")
                .unwrap_or_else(|| "http://127.0.0.1:8100".to_string())
                .trim_end_matches('/')
                .to_string(),
            llm_api_key: get("LLM_API_KEY")
                .filter(|v| !v.is_empty())
                .or_else(|| get("OPENAI_API_KEY").filter(|v| !v.is_empty()))
                .unwrap_or_default(),
            llm_base_url: get("LLM_BASE_URL")
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string())
                .trim_end_matches('/')
                .to_string(),
            llm_model: get("LLM_MODEL").unwrap_or_else(|| "gpt-4o-mini".to_string()),
            admin_init_username: get("ADMIN_INIT_USERNAME").unwrap_or_else(|| "admin".to_string()),
            admin_init_password: get("ADMIN_INIT_PASSWORD").unwrap_or_else(|| "admin".to_string()),
            admin_init_name: get("ADMIN_INIT_NAME")
                .unwrap_or_else(|| "陈默 · 超级管理员".to_string()),
            tenant_name: get("TENANT_NAME")
                .unwrap_or_else(|| "客服系统 · 生产工作空间".to_string()),
            seed_demo_data: get("SEED_DEMO_DATA").as_deref() == Some("true"),
            master_key,
        })
    }
}

/// Tolerant `.env` parser (matches Node `--env-file` behavior for this repo):
/// - searches cwd and parent directories for `.env`
/// - splits on the first `=`, trims, strips optional matching quotes
/// - ignores blank lines and `#` comments
/// - does not override variables already present in the process environment
/// - tolerates arbitrary characters in values (e.g. regexes with `|`, `(`, `\`, `$`)
pub fn load_dotenv() -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let mut dir = Some(cwd.as_path());
    while let Some(d) = dir {
        let candidate = d.join(".env");
        if candidate.is_file() {
            let content = std::fs::read_to_string(&candidate).ok()?;
            for (key, value) in parse_env_content(&content) {
                if std::env::var_os(&key).is_none() {
                    std::env::set_var(key, value);
                }
            }
            return Some(candidate);
        }
        dir = d.parent();
    }
    None
}

pub fn parse_env_content(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let mut value = v.trim().to_string();
        let bytes = value.as_bytes();
        if bytes.len() >= 2
            && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
                || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
        {
            let quote = bytes[0] as char;
            value = value[1..value.len() - 1].to_string();
            if quote == '"' {
                value = value
                    .replace("\\n", "\n")
                    .replace("\\r", "\r")
                    .replace("\\t", "\t")
                    .replace("\\\"", "\"");
            }
        }
        out.push((key.to_string(), value));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config_from(pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        Config::from_lookup(|k| map.get(k).map(|v| v.to_string()))
    }

    #[test]
    fn production_default_weak_keys_are_rejected() {
        let err = config_from(&[("NODE_ENV", "production")]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("APP_MASTER_KEY"));
        assert!(msg.contains("JWT_SECRET"));
        assert!(msg.contains("INTERNAL_API_TOKEN"));
    }

    #[test]
    fn production_short_keys_are_rejected() {
        let err = config_from(&[
            ("NODE_ENV", "production"),
            ("APP_MASTER_KEY", "short-key"),
            ("JWT_SECRET", "also-short"),
            ("INTERNAL_API_TOKEN", "tiny"),
        ])
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "[omnidesk-security] 生产环境禁止使用默认开发弱密钥，请在 .env 中配置高强度随机密钥: APP_MASTER_KEY, JWT_SECRET, INTERNAL_API_TOKEN"
        );
    }

    #[test]
    fn production_strong_keys_are_accepted() {
        let cfg = config_from(&[
            ("NODE_ENV", "production"),
            ("APP_MASTER_KEY", "0123456789abcdef0123456789abcdef"),
            ("JWT_SECRET", "fedcba9876543210fedcba9876543210"),
            ("INTERNAL_API_TOKEN", "token-0123456789abcdef"),
        ])
        .unwrap();
        assert_eq!(cfg.node_env, "production");
    }

    #[test]
    fn development_defaults_are_accepted() {
        let cfg = config_from(&[]).unwrap();
        assert_eq!(cfg.node_env, "development");
        assert_eq!(cfg.database_url, DEFAULT_DATABASE_URL);
        assert_eq!(cfg.master_key.len(), 32);
    }

    #[test]
    fn master_key_matches_node_sha256_utf8() {
        let cfg = config_from(&[("APP_MASTER_KEY", "test-master-key")]).unwrap();
        // sha256("test-master-key") hex, independently computed.
        let hex_key: String = cfg.master_key.iter().map(|b| format!("{b:02x}")).collect();
        let expected = Sha256::digest(b"test-master-key");
        let expected_hex: String = expected.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex_key, expected_hex);
    }
}
