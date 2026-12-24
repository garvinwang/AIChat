//! Port of apps/api/src/modules/releases.controller.ts and
//! apps/api/src/modules/system.controller.ts (task 4.2).

use crate::audit::{self, AuditActor};
use crate::auth::{client_ip, Actor};
use crate::config::DEFAULT_INTERNAL_API_TOKEN;
use crate::crypto::sha256_hex;
use crate::error::ApiError;
use crate::faq_engine::{compile_theme_from_dir, render_theme_page};
use crate::faq_portal_config::is_valid_theme_key;
use crate::migrate::DEFAULT_TENANT_ID;
use crate::state::AppState;
use crate::storage::join_key;
use crate::util::{iso_utc, js_encode_uri_component, js_len, js_slice, js_string, js_truthy};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, FromRequest, Multipart, Path, Query, Request, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Datelike, Local, Utc};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tar::{Archive, Builder, EntryType, Header};
use uuid::Uuid;

const ALLOWED_STATIC_EXTS: &[&str] = &[
    ".html", ".js", ".mjs", ".css", ".svg", ".png", ".jpg", ".jpeg", ".webp", ".gif", ".ico",
    ".woff", ".woff2", ".ttf", ".eot", ".json", ".map", ".txt", ".webmanifest",
];
const ALLOWED_THEME_EXTS: &[&str] = &[
    ".hbs", ".css", ".js", ".mjs", ".json", ".svg", ".png", ".jpg", ".jpeg", ".webp", ".gif",
    ".ico", ".woff", ".woff2", ".ttf", ".txt", ".map",
];

const MAX_RELEASE_FILES: usize = 2000;
const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 150 * 1024 * 1024;
const KEEP_LOCAL_RELEASES: usize = 10;

const MAX_SOURCE_FILES: usize = 6000;
const MAX_SOURCE_UNCOMPRESSED_BYTES: u64 = 200 * 1024 * 1024;
const KEEP_LOCAL_SYSTEM_ARCHIVES: usize = 8;

const MAX_RELEASE_BUNDLE_BYTES: usize = 55 * 1024 * 1024;
const MAX_SYSTEM_BUNDLE_BYTES: usize = 80 * 1024 * 1024;

const ALLOWED_UPLOAD_TOP_ENTRIES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "tsconfig.base.json",
    ".gitignore",
    ".github",
    ".env.example",
    ".env.production.example",
    "LICENSE",
    "README.md",
    "docker-compose.yml",
    "docker-compose.prod.yml",
    "apps",
    "packages",
    "infra",
    "docs",
    "prototype",
    "skills",
    "rust",
];

const ALLOWED_TOP_ENTRIES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "tsconfig.base.json",
    ".gitignore",
    ".github",
    ".env.example",
    ".env.production.example",
    "LICENSE",
    "README.md",
    "docker-compose.yml",
    "docker-compose.prod.yml",
    "apps",
    "packages",
    "infra",
    "docs",
    "prototype",
    "skills",
];

const EXCLUDED_DIR_NAMES: &[&str] = &[
    "node_modules",
    "dist",
    ".venv",
    "__pycache__",
    ".git",
    "data",
    ".turbo",
    ".cache",
    "target",
];

const MANAGED_DIRS: &[&str] = &[
    "apps/api/src",
    "apps/ai-engine/app",
    "apps/cli/src",
    "apps/console/src",
    "apps/widget/src",
    "apps/faq-portal/themes",
    "packages/faq-engine/src",
    "packages/shared/src",
    "packages/ui-tokens",
    "infra",
    "docs",
    "prototype",
    "skills/omnidesk-admin",
    "rust",
];

const WORKSPACE_CONFIGS: &[&str] = &[
    "apps/api/package.json",
    "apps/api/tsconfig.json",
    "apps/api/Dockerfile",
    "apps/ai-engine/pyproject.toml",
    "apps/ai-engine/Dockerfile",
    "apps/cli/package.json",
    "apps/cli/tsconfig.json",
    "apps/console/package.json",
    "apps/console/tsconfig.json",
    "apps/console/index.html",
    "apps/console/vite.config.ts",
    "apps/widget/package.json",
    "apps/widget/build.mjs",
    "apps/faq-portal/package.json",
    "apps/faq-portal/build.mjs",
    "packages/faq-engine/package.json",
    "packages/faq-engine/tsconfig.json",
    "packages/shared/package.json",
];

static ACTIVE_TARGET_LOCKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static SYSTEM_DEPLOYING: AtomicBool = AtomicBool::new(false);
static PROCESS_START: OnceLock<Instant> = OnceLock::new();

pub fn router() -> Router<Arc<AppState>> {
    let _ = PROCESS_START.get_or_init(Instant::now);
    Router::new()
        .route("/api/v1/releases/current", get(get_current_releases))
        .route("/api/v1/releases/faq-portal/themes", get(list_faq_portal_themes))
        .route("/api/v1/releases/faq-portal/export", get(export_faq_portal_theme))
        .route("/api/v1/releases/export", get(export_target_bundle))
        .route("/api/v1/releases", get(list_releases))
        .route("/api/v1/releases/deploy", post(deploy_release))
        .route("/api/v1/releases/{releaseNo}/rollback", post(rollback_release))
        .route("/api/v1/system/status", get(get_system_status))
        .route("/api/v1/system/source-export", get(export_system_source))
        .route("/api/v1/system/deploy", post(deploy_system_code))
        .route("/api/v1/system/{releaseNo}/rollback", post(rollback_system_code))
}

// ---------------------------------------------------------------------------
// Generic helpers
// ---------------------------------------------------------------------------

fn internal<E: std::fmt::Display>(e: E) -> ApiError {
    ApiError::Internal(e.to_string())
}

fn js_trim(s: &str) -> String {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
        .to_string()
}

fn js_slice_last(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() <= n {
        return s.to_string();
    }
    String::from_utf16_lossy(&units[units.len() - n..])
}

/// Node `path.extname` (POSIX) for a single path/filename string.
fn js_extname(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') {
        Some(idx) if idx > 0 => base[idx..].to_string(),
        _ => String::new(),
    }
}

fn row_opt_string(r: &PgRow, col: &str) -> Option<String> {
    r.try_get::<Option<String>, _>(col).ok().flatten()
}

fn row_string(r: &PgRow, col: &str) -> String {
    row_opt_string(r, col).unwrap_or_default()
}

fn row_bool(r: &PgRow, col: &str) -> bool {
    r.try_get::<Option<bool>, _>(col).ok().flatten().unwrap_or(false)
}

fn row_i64(r: &PgRow, col: &str) -> i64 {
    if let Ok(v) = r.try_get::<Option<i64>, _>(col) {
        return v.unwrap_or(0);
    }
    if let Ok(v) = r.try_get::<Option<i32>, _>(col) {
        return v.unwrap_or(0) as i64;
    }
    0
}

fn row_dt(r: &PgRow, col: &str) -> Option<DateTime<Utc>> {
    r.try_get::<Option<DateTime<Utc>>, _>(col).ok().flatten()
}

fn row_iso(r: &PgRow, col: &str) -> Value {
    match row_dt(r, col) {
        Some(dt) => Value::String(iso_utc(dt)),
        None => Value::Null,
    }
}

fn row_uuid_string(r: &PgRow, col: &str) -> String {
    r.try_get::<Uuid, _>(col)
        .map(|u| u.to_string())
        .unwrap_or_default()
}

fn normalize_target(raw: Option<&str>) -> String {
    match raw {
        Some("widget") => "widget".to_string(),
        Some("faq-portal") => "faq-portal".to_string(),
        _ => "console".to_string(),
    }
}

fn normalize_theme_key(target: &str, raw: Option<&str>) -> Result<String, ApiError> {
    if target != "faq-portal" {
        return Ok("default".to_string());
    }
    let raw_val = raw.unwrap_or("");
    let base = if raw_val.is_empty() { "default" } else { raw_val };
    let cleaned = js_trim(base).to_lowercase();
    if !is_valid_theme_key(&cleaned) {
        return Err(ApiError::BadRequest(format!(
            "主题标识格式无效（仅允许小写字母、数字和短横线，长度 1-48）：{raw_val}"
        )));
    }
    Ok(cleaned)
}

fn required_entry_for(target: &str) -> &'static str {
    match target {
        "widget" => "omnidesk.js",
        "faq-portal" => "layout.hbs",
        _ => "index.html",
    }
}

fn releases_repo_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join("docker-compose.yml").exists() {
        return cwd;
    }
    let up2 = cwd.join("../..");
    if up2.join("docker-compose.yml").exists() {
        return std::fs::canonicalize(&up2).unwrap_or(up2);
    }
    cwd
}

fn system_repo_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join("package.json").exists() && cwd.join("apps/api").exists() {
        return cwd;
    }
    let up2 = cwd.join("../..");
    if up2.join("package.json").exists() && up2.join("apps/api").exists() {
        return std::fs::canonicalize(&up2).unwrap_or(up2);
    }
    cwd
}

fn resolve_releases_root_for(state: &AppState, repo_root: &FsPath) -> PathBuf {
    let raw = state.cfg.releases_dir.as_str();
    if raw.is_empty() {
        return repo_root.join("data/releases");
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        repo_root.join(p)
    }
}

fn releases_root(state: &AppState) -> PathBuf {
    resolve_releases_root_for(state, &releases_repo_root())
}

fn system_releases_root(state: &AppState) -> PathBuf {
    resolve_releases_root_for(state, &system_repo_root())
}

fn system_releases_dir(state: &AppState) -> PathBuf {
    system_releases_root(state).join("system")
}

fn resolve_target_dir(releases_root: &FsPath, target: &str, theme_key: &str) -> PathBuf {
    if target == "faq-portal" {
        releases_root.join("faq-portal").join(theme_key)
    } else {
        releases_root.join(target)
    }
}

fn storage_root(state: &AppState) -> PathBuf {
    let raw = state.cfg.storage_dir.as_str();
    if raw.is_empty() {
        return system_repo_root().join("data/storage");
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        system_repo_root().join(p)
    }
}

async fn storage_put_buffer(state: &AppState, key: &str, body: &[u8]) -> Result<String, String> {
    let root = storage_root(state);
    let abs = join_key(&root, key).map_err(|e| e.to_string())?;
    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
    }
    let tmp = format!(
        "{}.tmp-{}-{}-{}",
        abs.display(),
        std::process::id(),
        Utc::now().timestamp_millis(),
        Uuid::new_v4()
    );
    let write_res: Result<(), String> = async {
        tokio::fs::write(&tmp, body).await.map_err(|e| e.to_string())?;
        tokio::fs::rename(&tmp, &abs).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;
    if let Err(err) = write_res {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(err);
    }
    Ok(format!("local://{key}"))
}

async fn storage_get_buffer(state: &AppState, key: &str) -> Result<Vec<u8>, String> {
    let root = storage_root(state);
    let abs = join_key(&root, key).map_err(|e| e.to_string())?;
    tokio::fs::read(&abs).await.map_err(|e| e.to_string())
}

async fn auth_actor(
    state: &AppState,
    headers: &HeaderMap,
    peer: &SocketAddr,
    scopes: &[&str],
) -> Result<Actor, ApiError> {
    let ip = client_ip(headers, peer);
    crate::auth::require_auth(state, headers, scopes, &ip).await
}

fn audit_actor_of(actor: Option<&Actor>) -> Option<AuditActor> {
    actor.map(AuditActor::from_actor)
}

fn actor_type_or(actor: Option<&Actor>, fallback: &str) -> String {
    actor
        .map(|a| a.actor_type.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn actor_id_or_null(actor: Option<&Actor>) -> Option<String> {
    actor.and_then(|a| {
        if a.actor_id.is_empty() {
            None
        } else {
            Some(a.actor_id.clone())
        }
    })
}

fn actor_label_or(actor: Option<&Actor>, fallback: &str) -> String {
    actor
        .map(|a| a.actor_label.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

// ---------------------------------------------------------------------------
// Multipart upload handling
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ParsedMultipart {
    file: Option<Vec<u8>>,
    fields: HashMap<String, String>,
}

fn multipart_bad_request(e: impl std::fmt::Display) -> ApiError {
    ApiError::BadRequest(format!("Multipart: {e}"))
}

fn payload_too_large() -> ApiError {
    ApiError::Raw {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        body: json!({
            "message": "File too large",
            "error": "Payload Too Large",
            "statusCode": 413,
        }),
    }
}

async fn parse_upload(mut mp: Multipart, max_bytes: usize) -> Result<ParsedMultipart, ApiError> {
    let mut out = ParsedMultipart::default();
    loop {
        let field_res = mp.next_field().await;
        let field = match field_res {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return Err(multipart_bad_request(e)),
        };
        let name = field.name().unwrap_or("").to_string();
        if name == "bundle" {
            let mut field = field;
            let mut data: Vec<u8> = Vec::new();
            loop {
                match field.chunk().await {
                    Ok(Some(chunk)) => {
                        if data.len() + chunk.len() > max_bytes {
                            return Err(payload_too_large());
                        }
                        data.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(e) => return Err(multipart_bad_request(e)),
                }
            }
            if out.file.is_none() {
                out.file = Some(data);
            }
        } else {
            match field.text().await {
                Ok(text) => {
                    out.fields.insert(name, text);
                }
                Err(e) => return Err(multipart_bad_request(e)),
            }
        }
    }
    Ok(out)
}

/// Mirrors Nest FileInterceptor + multer: non-multipart requests simply leave
/// `file`/`body` empty and are handled as a missing bundle by the caller.
async fn read_upload_request(
    state: &Arc<AppState>,
    req: Request,
    max_bytes: usize,
) -> Result<ParsedMultipart, ApiError> {
    let is_multipart = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().starts_with("multipart/form-data"))
        .unwrap_or(false);
    if !is_multipart {
        return Ok(ParsedMultipart::default());
    }
    let mp = Multipart::from_request(req, state)
        .await
        .map_err(|e| multipart_bad_request(e))?;
    parse_upload(mp, max_bytes).await
}

// ---------------------------------------------------------------------------
// Tarball validation / extraction / creation
// ---------------------------------------------------------------------------

fn validate_and_extract_release_tarball(
    tar_buf: &[u8],
    dest_dir: &FsPath,
    required_entry: &str,
    target: &str,
) -> Result<(i64, i64), ApiError> {
    let allowed: &[&str] = if target == "faq-portal" {
        ALLOWED_THEME_EXTS
    } else {
        ALLOWED_STATIC_EXTS
    };
    let mut file_count: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut has_required = false;
    let mut violations: Vec<String> = Vec::new();
    {
        let decoder = GzDecoder::new(Cursor::new(tar_buf));
        let mut archive = Archive::new(decoder);
        let entries = archive.entries().map_err(internal)?;
        for entry_res in entries {
            let entry = entry_res.map_err(internal)?;
            let raw_bytes = entry.path_bytes();
            let raw_path = String::from_utf8_lossy(&raw_bytes).to_string();
            let entry_path = raw_path
                .strip_prefix("./")
                .unwrap_or(&raw_path)
                .to_string();
            if entry_path.is_empty() {
                continue;
            }
            let et = entry.header().entry_type();
            if entry_path.starts_with('/')
                || entry_path.contains("..")
                || entry_path.contains('\\')
            {
                if violations.len() < 5 {
                    violations.push(format!("非法路径: {raw_path}"));
                }
                continue;
            }
            if et.is_symlink() || et.is_hard_link() {
                if violations.len() < 5 {
                    violations.push(format!("禁止归档包含软/硬链接: {raw_path}"));
                }
                continue;
            }
            if et.is_file() {
                file_count += 1;
                total_bytes += entry.size();
                let ext = js_extname(&entry_path).to_lowercase();
                if !allowed.contains(&ext.as_str()) && violations.len() < 5 {
                    violations.push(format!(
                        "不允许的静态文件后缀 ({ext}): {entry_path}"
                    ));
                }
                if entry_path == required_entry {
                    has_required = true;
                }
            }
        }
    }

    if !violations.is_empty() {
        return Err(ApiError::BadRequest(format!(
            "发布包安全校验未通过: {}",
            violations.join("; ")
        )));
    }
    if file_count == 0 || file_count > MAX_RELEASE_FILES as u64 {
        return Err(ApiError::BadRequest(format!(
            "发布包文件数量异常 ({file_count})，允许范围 1–{MAX_RELEASE_FILES}"
        )));
    }
    if total_bytes > MAX_TOTAL_UNCOMPRESSED_BYTES {
        let mb = (MAX_TOTAL_UNCOMPRESSED_BYTES as f64 / 1024.0 / 1024.0).round() as i64;
        return Err(ApiError::BadRequest(format!(
            "发布包解压总大小超限（>{mb}MB）"
        )));
    }
    if !has_required {
        return Err(ApiError::BadRequest(format!(
            "发布包缺少必需入口文件: {required_entry}"
        )));
    }

    std::fs::create_dir_all(dest_dir).map_err(internal)?;
    let decoder = GzDecoder::new(Cursor::new(tar_buf));
    let mut archive = Archive::new(decoder);
    archive.set_preserve_permissions(true);
    archive.unpack(dest_dir).map_err(internal)?;
    Ok((file_count as i64, total_bytes as i64))
}

fn validate_and_extract_source_tarball(
    tar_buf: &[u8],
    stage_dir: &FsPath,
) -> Result<(i64, i64), ApiError> {
    let mut file_count: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut has_root_pkg = false;
    let mut has_api_pkg = false;
    let mut has_rust_manifest = false;
    let mut violations: Vec<String> = Vec::new();
    {
        let decoder = GzDecoder::new(Cursor::new(tar_buf));
        let mut archive = Archive::new(decoder);
        let entries = archive.entries().map_err(internal)?;
        for entry_res in entries {
            let entry = entry_res.map_err(internal)?;
            let raw_bytes = entry.path_bytes();
            let raw_path = String::from_utf8_lossy(&raw_bytes).to_string();
            let replaced = raw_path.replace('\\', "/");
            let entry_path = replaced
                .strip_prefix("./")
                .unwrap_or(&replaced)
                .to_string();
            if entry_path.is_empty() {
                continue;
            }
            let et = entry.header().entry_type();
            if entry_path.starts_with('/')
                || entry_path.split('/').any(|seg| seg == "..")
            {
                if violations.len() < 5 {
                    violations.push(format!("非法路径穿越: {raw_path}"));
                }
                continue;
            }
            if et.is_symlink() || et.is_hard_link() {
                if violations.len() < 5 {
                    violations.push(format!("禁止包含软/硬链接: {raw_path}"));
                }
                continue;
            }
            if is_forbidden_relative_path(&entry_path) {
                if violations.len() < 5 {
                    violations.push(format!("禁止上传敏感或运行时路径: {entry_path}"));
                }
                continue;
            }
            let top_seg = entry_path.split('/').next().unwrap_or("");
            if !ALLOWED_UPLOAD_TOP_ENTRIES.contains(&top_seg) {
                if violations.len() < 5 {
                    violations.push(format!("不在白名单内的顶层路径: {entry_path}"));
                }
                continue;
            }
            if et.is_file() {
                file_count += 1;
                total_bytes += entry.size();
                if entry_path == "package.json" {
                    has_root_pkg = true;
                }
                if entry_path == "apps/api/package.json" {
                    has_api_pkg = true;
                }
                if entry_path == "rust/Cargo.toml" {
                    has_rust_manifest = true;
                }
            }
        }
    }

    if !violations.is_empty() {
        return Err(ApiError::BadRequest(format!(
            "系统代码包安全校验未通过: {}",
            violations.join("; ")
        )));
    }
    if file_count == 0 || file_count > MAX_SOURCE_FILES as u64 {
        return Err(ApiError::BadRequest(format!(
            "代码包文件数异常 ({file_count})，允许范围 1–{MAX_SOURCE_FILES}"
        )));
    }
    if total_bytes > MAX_SOURCE_UNCOMPRESSED_BYTES {
        return Err(ApiError::BadRequest(
            "代码包解压总大小超过 200MB 限制".to_string(),
        ));
    }
    if !has_root_pkg || (!has_api_pkg && !has_rust_manifest) {
        return Err(ApiError::BadRequest(
            "代码包缺少根目录 package.json、apps/api/package.json 或 rust/Cargo.toml".to_string(),
        ));
    }

    std::fs::create_dir_all(stage_dir).map_err(internal)?;
    let decoder = GzDecoder::new(Cursor::new(tar_buf));
    let mut archive = Archive::new(decoder);
    archive.set_preserve_permissions(true);
    archive.unpack(stage_dir).map_err(internal)?;
    Ok((file_count as i64, total_bytes as i64))
}

fn extract_tar_to_dir(tar_path: &FsPath, dest_dir: &FsPath) -> Result<(), String> {
    let bytes = std::fs::read(tar_path).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dest_dir).map_err(|e| e.to_string())?;
    let decoder = GzDecoder::new(Cursor::new(&bytes));
    let mut archive = Archive::new(decoder);
    archive.unpack(dest_dir).map_err(|e| e.to_string())
}

fn build_tar_gz_files(cwd: &FsPath, rel_files: &[String], portable: bool) -> Result<Vec<u8>, String> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);
    for rel in rel_files {
        let abs = cwd.join(rel);
        let meta = std::fs::metadata(&abs).map_err(|e| e.to_string())?;
        if !meta.is_file() {
            continue;
        }
        let data = std::fs::read(&abs).map_err(|e| e.to_string())?;
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(data.len() as u64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode() & 0o777;
            header.set_mode(if mode == 0 { 0o644 } else { mode });
        }
        #[cfg(not(unix))]
        {
            header.set_mode(0o644);
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        header.set_mtime(mtime);
        header.set_uid(0);
        header.set_gid(0);
        if !portable {
            // uid/gid are still normalised to 0 for deterministic archives.
        }
        builder
            .append_data(&mut header, rel, Cursor::new(&data))
            .map_err(|e| e.to_string())?;
    }
    let encoder = builder.into_inner().map_err(|e| e.to_string())?;
    encoder.finish().map_err(|e| e.to_string())
}

fn collect_dir_files_recursive(
    root: &FsPath,
    rel: &str,
    out: &mut Vec<String>,
) -> std::io::Result<()> {
    let abs = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let meta = std::fs::symlink_metadata(&abs)?;
    if meta.file_type().is_dir() {
        let mut names: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(&abs)? {
            let entry = entry?;
            names.push(entry.file_name().to_string_lossy().to_string());
        }
        names.sort();
        for name in names {
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            collect_dir_files_recursive(root, &child, out)?;
        }
    } else if meta.file_type().is_file() {
        out.push(rel.replace('\\', "/"));
    } else if meta.file_type().is_symlink() {
        if let Ok(target_meta) = std::fs::metadata(&abs) {
            if target_meta.is_file() {
                out.push(rel.replace('\\', "/"));
            }
        }
    }
    Ok(())
}

fn build_release_export_tar(src_dir: &FsPath) -> Result<Vec<u8>, ApiError> {
    let mut names: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(src_dir).map_err(internal)? {
        let entry = entry.map_err(internal)?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "release-meta.json" || name.starts_with('.') {
            continue;
        }
        names.push(name);
    }
    names.sort();
    let mut rels: Vec<String> = Vec::new();
    for name in names {
        collect_dir_files_recursive(src_dir, &name, &mut rels).map_err(internal)?;
    }
    build_tar_gz_files(src_dir, &rels, false).map_err(ApiError::Internal)
}

fn gzip_download_response(bytes: Vec<u8>, filename: &str) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    let headers = resp.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(CONTENT_DISPOSITION, value);
    }
    resp
}

// ---------------------------------------------------------------------------
// FAQ theme validation gate (packages/faq-engine validateFaqThemeDir)
// ---------------------------------------------------------------------------

fn has_title_tag(html: &str) -> bool {
    let lower = html.to_lowercase();
    let mut offset = 0usize;
    while let Some(pos) = lower[offset..].find("<title") {
        let end = offset + pos + "<title".len();
        if let Some(ch) = lower[end..].chars().next() {
            if ch == '>' || ch.is_whitespace() {
                return true;
            }
        } else {
            return false;
        }
        offset = end;
    }
    false
}

fn smoke_card_one() -> Value {
    json!({
        "id": "faq-1",
        "slug": "spa-route-context-tracking",
        "url": "/p/spa-route-context-tracking",
        "question": "React / Next.js 单页应用接入客服 Widget 后，切换路由上下文会自动同步吗？",
        "summary": "支持自动同步。开启 SPA 路由自动监听后自动追踪 pushState 与 popstate 事件，也可通过 window.OmniDesk.setContext 传入业务属性。",
        "category": "技术接入",
        "categoryUrl": "/category/%E6%8A%80%E6%9C%AF%E6%8E%A5%E5%85%A5",
        "keywords": ["SPA 路由", "Next.js", "Widget 接入"],
        "siteName": "智云科技官网",
        "siteShortName": "智云官网",
        "siteKey": "sk_demo_zhiyun_01",
        "version": 2,
        "pageViews": 326,
        "questionHitCount": 18,
        "helpfulYes": 42,
        "helpfulNo": 1,
        "updatedAt": "2026-12-10T08:00:00.000Z",
        "updatedDate": "2026-12-10"
    })
}

fn smoke_card_two() -> Value {
    json!({
        "id": "faq-2",
        "slug": "private-deployment-pricing",
        "url": "/p/private-deployment-pricing",
        "question": "多品牌官网能否统一后台管理 AI 客服并支持私有化部署？",
        "summary": "支持单后台管理无限多品牌白标站点与独立 FAQ 域名，并提供 Docker Compose / Kubernetes 私有化交付方案。",
        "category": "价格方案",
        "categoryUrl": "/category/%E4%BB%B7%E6%A0%BC%E6%96%B9%E6%A1%88",
        "keywords": ["私有化部署", "多站点白标", "企业版"],
        "siteName": "智云科技官网",
        "siteShortName": "智云官网",
        "siteKey": "sk_demo_zhiyun_01",
        "version": 3,
        "pageViews": 512,
        "questionHitCount": 25,
        "helpfulYes": 63,
        "helpfulNo": 2,
        "updatedAt": "2026-12-11T09:30:00.000Z",
        "updatedDate": "2026-12-11"
    })
}

fn smoke_fixtures(theme_key: &str, release_no: &str) -> HashMap<&'static str, Value> {
    let card1 = smoke_card_one();
    let card2 = smoke_card_two();
    let base = json!({
        "themeKey": theme_key,
        "releaseNo": release_no,
        "site": {
            "id": "22222222-2222-4222-8222-222222222299",
            "siteKey": "sk_demo_zhiyun_01",
            "name": "智云科技官网",
            "shortName": "智云官网",
            "portalTitle": "智云科技 · 帮助中心",
            "portalSubtitle": "基于权威知识库与真实客户问答持续进化的官方 FAQ 文档中心",
            "themeColor": "#0F62FE",
            "logoUrl": "",
            "faviconUrl": "",
            "homeUrl": "https://www.example.com",
            "footerText": "© 2026 智云科技 · 由 客服系统（AIChat）自进化 FAQ 引擎驱动",
            "headerLinks": [
                { "label": "产品官网", "url": "https://www.example.com", "external": true },
                { "label": "更新日志", "url": "https://www.example.com/changelog", "external": true }
            ],
            "embedWidget": true,
            "isGlobalHub": false,
            "isCustomDomain": true,
            "primaryDomain": "help.example.com"
        },
        "paths": {
            "mode": "custom_domain",
            "basePath": "",
            "home": "/",
            "list": "/list",
            "sitemap": "/sitemap.xml",
            "assetBase": format!("/faq-assets/{theme_key}"),
            "assetVersion": release_no,
            "feedbackApiBase": "/api/v1/public/faqs",
            "widgetScriptUrl": "/widget/omnidesk.js"
        },
        "customCss": "",
        "nowYear": 2026
    });

    let categories = json!([
        { "name": "技术接入", "count": 9, "url": "/category/%E6%8A%80%E6%9C%AF%E6%8E%A5%E5%85%A5" },
        { "name": "价格方案", "count": 6, "url": "/category/%E4%BB%B7%E6%A0%BC%E6%96%B9%E6%A1%88" },
        { "name": "售后政策", "count": 5, "url": "/category/%E5%94%AE%E5%90%8E%E6%94%BF%E7%AD%96" },
        { "name": "常见问题", "count": 4, "url": "/category/%E5%B8%B8%E8%A7%81%E9%97%AE%E9%A2%98" }
    ]);
    let hot_keywords = json!([
        { "keyword": "私有化部署", "count": 18, "url": "/tag/%E7%A7%81%E6%9C%89%E5%8C%96%E9%83%A8%E7%BD%B2" },
        { "keyword": "SPA 路由", "count": 15, "url": "/tag/SPA%20%E8%B7%AF%E7%94%B1" },
        { "keyword": "独立域名", "count": 12, "url": "/tag/%E7%8B%AC%E7%AB%8B%E5%9F%9F%E5%90%8D" }
    ]);

    let mut home = base.clone();
    if let Some(obj) = home.as_object_mut() {
        obj.insert("pageType".into(), json!("home"));
        obj.insert(
            "seo".into(),
            json!({
                "title": "智云科技 · 帮助中心",
                "description": "智云科技官方常见问题与操作指南",
                "keywords": ["私有化部署", "SPA 路由", "多站点白标"],
                "canonicalUrl": "https://help.example.com/",
                "robots": "index,follow",
                "ogType": "website",
                "jsonLd": [{
                    "@context": "https://schema.org",
                    "@type": "FAQPage",
                    "mainEntity": [
                        { "@type": "Question", "name": card1["question"], "acceptedAnswer": { "@type": "Answer", "text": card1["summary"] } },
                        { "@type": "Question", "name": card2["question"], "acceptedAnswer": { "@type": "Answer", "text": card2["summary"] } }
                    ]
                }]
            }),
        );
        obj.insert(
            "home".into(),
            json!({
                "totalFaqs": 24,
                "totalCategories": 4,
                "hotKeywords": hot_keywords,
                "categories": categories,
                "featuredFaqs": [card1, card2],
                "recentFaqs": [card2, card1]
            }),
        );
    }

    let mut list = base.clone();
    if let Some(obj) = list.as_object_mut() {
        obj.insert("pageType".into(), json!("list"));
        obj.insert(
            "seo".into(),
            json!({
                "title": "全部常见问题 - 智云科技 · 帮助中心",
                "description": "按分类与关键词浏览全部公开 FAQ 文档",
                "keywords": ["FAQ", "帮助中心"],
                "canonicalUrl": "https://help.example.com/list",
                "robots": "index,follow",
                "ogType": "website",
                "jsonLd": [],
                "prevUrl": null,
                "nextUrl": "/list?page=2"
            }),
        );
        obj.insert(
            "list".into(),
            json!({
                "query": "",
                "activeCategory": "",
                "activeTag": "",
                "sort": "hot",
                "sortUrls": {
                    "hot": "/list?sort=hot",
                    "newest": "/list?sort=newest",
                    "helpful": "/list?sort=helpful"
                },
                "total": 24,
                "categories": categories,
                "popularTags": hot_keywords,
                "items": [card1, card2],
                "pagination": {
                    "page": 1,
                    "pageSize": 12,
                    "total": 24,
                    "totalPages": 2,
                    "hasPrev": false,
                    "hasNext": true,
                    "prevUrl": null,
                    "nextUrl": "/list?page=2",
                    "pages": [
                        { "number": 1, "url": "/list?page=1", "active": true },
                        { "number": 2, "url": "/list?page=2", "active": false }
                    ]
                }
            }),
        );
    }

    let mut detail = base.clone();
    if let Some(obj) = detail.as_object_mut() {
        obj.insert("pageType".into(), json!("detail"));
        let card1_keywords = ["SPA 路由", "Next.js", "Widget 接入"];
        let keyword_items: Vec<Value> = card1_keywords
            .iter()
            .map(|k| json!({ "keyword": k, "url": format!("/tag/{}", js_encode_uri_component(k)) }))
            .collect();
        obj.insert(
            "seo".into(),
            json!({
                "title": format!("{} - 智云科技 · 帮助中心", card1["question"].as_str().unwrap_or("")),
                "description": card1["summary"],
                "keywords": card1["keywords"],
                "canonicalUrl": "https://help.example.com/p/spa-route-context-tracking",
                "robots": "index,follow",
                "ogType": "article",
                "jsonLd": [{
                    "@context": "https://schema.org",
                    "@type": "FAQPage",
                    "mainEntity": [{
                        "@type": "Question",
                        "name": card1["question"],
                        "acceptedAnswer": { "@type": "Answer", "text": card1["summary"] }
                    }]
                }]
            }),
        );
        obj.insert(
            "detail".into(),
            json!({
                "id": card1["id"],
                "slug": card1["slug"],
                "question": card1["question"],
                "summary": card1["summary"],
                "answerHtml": "<h2 id=\"sec-1\">核心结论</h2><p>开启 SPA 路由自动监听即可自动同步上下文。</p><h2 id=\"sec-2\">代码示例</h2><pre data-lang=\"javascript\"><code>window.OmniDesk?.setContext({ page: \"pricing\" });</code></pre>",
                "category": card1["category"],
                "categoryUrl": card1["categoryUrl"],
                "keywords": keyword_items,
                "siteName": card1["siteName"],
                "version": 2,
                "pageViews": 326,
                "sourceConversationCount": 5,
                "helpfulYes": 42,
                "helpfulNo": 1,
                "updatedAt": card1["updatedAt"],
                "updatedDate": card1["updatedDate"],
                "toc": [
                    { "id": "sec-1", "level": 2, "text": "核心结论" },
                    { "id": "sec-2", "level": 2, "text": "代码示例" }
                ],
                "relatedFaqs": [card2],
                "prevFaq": null,
                "nextFaq": {
                    "slug": card2["slug"],
                    "question": card2["question"],
                    "url": card2["url"]
                }
            }),
        );
    }

    let mut unavailable = base;
    if let Some(obj) = unavailable.as_object_mut() {
        obj.insert("pageType".into(), json!("unavailable"));
        obj.insert(
            "seo".into(),
            json!({
                "title": "帮助中心暂未开放 - 智云科技",
                "description": "当前帮助中心正在维护或暂未对外开放",
                "keywords": [],
                "canonicalUrl": "https://help.example.com/",
                "robots": "noindex,nofollow",
                "ogType": "website",
                "jsonLd": []
            }),
        );
        obj.insert(
            "unavailable".into(),
            json!({
                "headline": "帮助中心暂未开放",
                "message": "当前站点正在升级或暂未启用在线 FAQ 帮助中心，请返回官网或联系在线顾问获取支持。",
                "homeUrl": "https://www.example.com",
                "homeLabel": "返回官网"
            }),
        );
    }

    let mut map = HashMap::new();
    map.insert("home", home);
    map.insert("list", list);
    map.insert("detail", detail);
    map.insert("unavailable", unavailable);
    map
}

fn validate_faq_theme_dir(theme_dir: &FsPath, expected_theme_key: Option<&str>) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();

    if !theme_dir.exists() || !theme_dir.is_dir() {
        return vec![format!("主题目录不存在: {}", theme_dir.display())];
    }

    for req in [
        "theme.json",
        "layout.hbs",
        "home.hbs",
        "list.hbs",
        "detail.hbs",
        "unavailable.hbs",
    ] {
        if !theme_dir.join(req).exists() {
            errors.push(format!("缺少必需文件: {req}"));
        }
    }

    fn walk_check(theme_dir: &FsPath, rel_dir: &str, errors: &mut Vec<String>) {
        let abs_dir = if rel_dir.is_empty() {
            theme_dir.to_path_buf()
        } else {
            theme_dir.join(rel_dir)
        };
        let Ok(read) = std::fs::read_dir(&abs_dir) else {
            return;
        };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".DS_Store"
                || name == "Thumbs.db"
                || name == ".git"
                || name == "release-meta.json"
                || name.starts_with("._")
            {
                continue;
            }
            let rel_path = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                errors.push(format!("禁止主题包包含符号链接: {rel_path}"));
                continue;
            }
            if ft.is_dir() {
                walk_check(theme_dir, &rel_path, errors);
            } else if ft.is_file() {
                let ext = js_extname(&name).to_lowercase();
                if !ALLOWED_THEME_EXTS.contains(&ext.as_str()) {
                    let shown = if ext.is_empty() { "无后缀" } else { ext.as_str() };
                    errors.push(format!("不允许的文件后缀 ({shown}): {rel_path}"));
                }
            }
        }
    }
    walk_check(theme_dir, "", &mut errors);

    if !errors.is_empty() {
        return errors;
    }

    let manifest_raw = match std::fs::read_to_string(theme_dir.join("theme.json")) {
        Ok(s) => s,
        Err(e) => {
            errors.push(format!("theme.json 解析失败: {e}"));
            return errors;
        }
    };
    let parsed: Value = match serde_json::from_str(&manifest_raw) {
        Ok(v) => v,
        Err(e) => {
            errors.push(format!("theme.json 解析失败: {e}"));
            return errors;
        }
    };
    let name_ok = matches!(parsed.get("name"), Some(Value::String(s)) if !s.is_empty());
    if !name_ok {
        errors.push("theme.json 缺少有效的 name 字段".to_string());
    }
    if let Some(tk) = parsed.get("themeKey") {
        if js_truthy(Some(tk)) {
            let tk_string = js_string(Some(tk));
            if !is_valid_theme_key(&tk_string) {
                errors.push(format!("theme.json 中 themeKey 格式非法: {tk_string}"));
            }
        }
    }

    let bundle = match compile_theme_from_dir(theme_dir) {
        Ok(b) => b,
        Err(e) => {
            errors.push(format!("模板预编译失败: {e}"));
            return errors;
        }
    };

    let effective_theme = expected_theme_key
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            if bundle.theme_key.is_empty() {
                None
            } else {
                Some(bundle.theme_key.clone())
            }
        })
        .unwrap_or_else(|| "default".to_string());
    let fixtures = smoke_fixtures(&effective_theme, "DRYRUN-000");
    let detail_question = fixtures
        .get("detail")
        .and_then(|v| v.pointer("/detail/question"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let home_portal_title = fixtures
        .get("home")
        .and_then(|v| v.pointer("/site/portalTitle"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    for page_type in ["home", "list", "detail", "unavailable"] {
        let Some(ctx) = fixtures.get(page_type) else {
            continue;
        };
        match render_theme_page(&bundle, ctx) {
            Ok(html) => {
                if html.is_empty() || js_len(html.trim()) < 80 {
                    errors.push(format!("页面 {page_type}.hbs 试渲染输出为空或过短"));
                    continue;
                }
                if !has_title_tag(&html) {
                    errors.push(format!(
                        "页面 {page_type} 缺少 <title> 标签（请在 layout.hbs 保留 SEO 标题）"
                    ));
                }
                if page_type == "detail" {
                    if !html.contains("rel=\"canonical\"") && !html.contains("rel='canonical'") {
                        // warning only, match TS
                    }
                    if !detail_question.is_empty() && !html.contains(&detail_question) {
                        errors.push(
                            "detail.hbs 试渲染未输出 FAQ 问题标题（detail.question）".to_string(),
                        );
                    }
                }
                if page_type == "home"
                    && !home_portal_title.is_empty()
                    && !html.contains(&home_portal_title)
                {
                    // warning only, match TS
                }
            }
            Err(e) => {
                errors.push(format!("页面 {page_type}.hbs 试渲染报错: {e}"));
            }
        }
    }

    errors
}

// ---------------------------------------------------------------------------
// Release filesystem helpers
// ---------------------------------------------------------------------------

fn acquire_target_lock(lock_key: &str) -> Result<TargetLockGuard, ApiError> {
    let locks = ACTIVE_TARGET_LOCKS.get_or_init(|| Mutex::new(HashSet::new()));
    let mut set = locks.lock().unwrap_or_else(|e| e.into_inner());
    if set.contains(lock_key) {
        return Err(ApiError::BadRequest(format!(
            "目标 {lock_key} 正在执行发布或回滚，请稍后重试"
        )));
    }
    set.insert(lock_key.to_string());
    Ok(TargetLockGuard {
        key: lock_key.to_string(),
    })
}

struct TargetLockGuard {
    key: String,
}

impl Drop for TargetLockGuard {
    fn drop(&mut self) {
        let locks = ACTIVE_TARGET_LOCKS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut set = locks.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.key);
    }
}

fn copy_dir_recursive(src: &FsPath, dest: &FsPath) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let src_path = entry.path();
        let dest_path = dest.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&src_path, &dest_path)?;
        } else if ft.is_file() {
            std::fs::copy(&src_path, &dest_path)?;
        }
    }
    Ok(())
}

fn sync_release_to_active_dir(target_dir: &FsPath, release_no: &str) -> std::io::Result<()> {
    let src_dir = target_dir.join(release_no);
    let current_dir = target_dir.join("current");

    if let Ok(st) = std::fs::symlink_metadata(&current_dir) {
        if st.file_type().is_symlink() || !st.is_dir() {
            if st.file_type().is_dir() {
                let _ = std::fs::remove_dir_all(&current_dir);
            } else {
                let _ = std::fs::remove_file(&current_dir);
            }
        }
    }
    std::fs::create_dir_all(&current_dir)?;

    let entry_names: HashSet<&str> = [
        "index.html",
        "omnidesk.js",
        "chat-page.js",
        "chat-page.css",
        "preview.html",
        "release-meta.json",
        "theme.json",
        "layout.hbs",
        "home.hbs",
        "list.hbs",
        "detail.hbs",
        "unavailable.hbs",
    ]
    .into_iter()
    .collect();
    let mut expected_files: HashSet<String> = HashSet::new();

    fn walk_copy(
        src_dir: &FsPath,
        current_dir: &FsPath,
        rel_dir: &str,
        phase: &str,
        entry_names: &HashSet<&str>,
        expected_files: &mut HashSet<String>,
    ) -> std::io::Result<()> {
        let abs_src = if rel_dir.is_empty() {
            src_dir.to_path_buf()
        } else {
            src_dir.join(rel_dir)
        };
        let abs_dest = if rel_dir.is_empty() {
            current_dir.to_path_buf()
        } else {
            current_dir.join(rel_dir)
        };
        std::fs::create_dir_all(&abs_dest)?;
        let mut entries: Vec<std::fs::DirEntry> = Vec::new();
        for entry in std::fs::read_dir(&abs_src)? {
            entries.push(entry?);
        }
        for entry in entries {
            let ft = entry.file_type()?;
            let name = entry.file_name().to_string_lossy().to_string();
            let rel_path = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            if ft.is_dir() {
                walk_copy(
                    src_dir,
                    current_dir,
                    &rel_path,
                    phase,
                    entry_names,
                    expected_files,
                )?;
            } else if ft.is_file() {
                expected_files.insert(rel_path.clone());
                let is_entry = (rel_dir.is_empty() && entry_names.contains(name.as_str()))
                    || name.ends_with(".hbs");
                if (phase == "assets" && !is_entry) || (phase == "entries" && is_entry) {
                    let src_path = src_dir.join(&rel_path);
                    let dest_path = current_dir.join(&rel_path);
                    let tmp_dest = format!(
                        "{}.tmp.{}",
                        dest_path.display(),
                        Utc::now().timestamp_millis()
                    );
                    std::fs::copy(&src_path, &tmp_dest)?;
                    std::fs::rename(&tmp_dest, &dest_path)?;
                }
            }
        }
        Ok(())
    }

    walk_copy(
        &src_dir,
        &current_dir,
        "",
        "assets",
        &entry_names,
        &mut expected_files,
    )?;
    walk_copy(
        &src_dir,
        &current_dir,
        "",
        "entries",
        &entry_names,
        &mut expected_files,
    )?;

    fn prune_stale(
        current_dir: &FsPath,
        rel_dir: &str,
        expected_files: &HashSet<String>,
    ) -> std::io::Result<()> {
        let abs_cur = if rel_dir.is_empty() {
            current_dir.to_path_buf()
        } else {
            current_dir.join(rel_dir)
        };
        let mut entries: Vec<std::fs::DirEntry> = Vec::new();
        for entry in std::fs::read_dir(&abs_cur)? {
            entries.push(entry?);
        }
        for entry in entries {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.contains(".tmp.") {
                continue;
            }
            let rel_path = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            let full_path = current_dir.join(&rel_path);
            let ft = entry.file_type()?;
            if ft.is_dir() {
                prune_stale(current_dir, &rel_path, expected_files)?;
                let empty = std::fs::read_dir(&full_path)?.next().is_none();
                if empty {
                    std::fs::remove_dir(&full_path)?;
                }
            } else if !expected_files.contains(&rel_path) {
                std::fs::remove_file(&full_path)?;
            }
        }
        Ok(())
    }

    prune_stale(&current_dir, "", &expected_files)?;
    Ok(())
}

fn prune_old_release_dirs(target_dir: &FsPath, active_release_no: &str) {
    let result: std::io::Result<()> = (|| {
        let mut entries: Vec<(String, SystemTime)> = Vec::new();
        for entry in std::fs::read_dir(target_dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !ft.is_dir() || name == active_release_no || name == "current" || name.starts_with('.')
            {
                continue;
            }
            let mtime = std::fs::metadata(entry.path())
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((name, mtime));
        }
        entries.sort_by(|a, b| b.1.cmp(&a.1));
        for (name, _) in entries.into_iter().skip(KEEP_LOCAL_RELEASES) {
            let _ = std::fs::remove_dir_all(target_dir.join(name));
        }
        Ok(())
    })();
    let _ = result;
}

fn ensure_default_release_dir_sync(
    releases_root: &FsPath,
    repo_root: &FsPath,
    target: &str,
    theme_key: &str,
    dist_rel_path: &str,
    init_release_no: &str,
    required_entries: &[&str],
) -> Result<(), String> {
    let target_dir = resolve_target_dir(releases_root, target, theme_key);
    std::fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
    let current_dir = target_dir.join("current");
    let primary_entry = required_entries[0];
    let src_dist = repo_root.join(dist_rel_path);

    if current_dir.join(primary_entry).exists() {
        for req_file in required_entries {
            let dest_file = current_dir.join(req_file);
            let src_file = src_dist.join(req_file);
            if !dest_file.exists() && src_file.exists() {
                let tmp_dest = format!(
                    "{}.tmp.{}",
                    dest_file.display(),
                    Utc::now().timestamp_millis()
                );
                std::fs::copy(&src_file, &tmp_dest).map_err(|e| e.to_string())?;
                std::fs::rename(&tmp_dest, &dest_file).map_err(|e| e.to_string())?;
            }
        }
        return Ok(());
    }

    if !src_dist.join(primary_entry).exists() {
        return Ok(());
    }

    let init_dir = target_dir.join(init_release_no);
    copy_dir_recursive(&src_dist, &init_dir).map_err(|e| e.to_string())?;
    let meta = json!({
        "target": target,
        "themeKey": theme_key,
        "releaseNo": init_release_no,
        "note": "Initial build snapshot",
        "deployedAt": iso_utc(Utc::now()),
    });
    std::fs::write(
        init_dir.join("release-meta.json"),
        serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    sync_release_to_active_dir(&target_dir, init_release_no).map_err(|e| e.to_string())?;
    Ok(())
}

fn ensure_default_release_dirs_sync(
    releases_root: &FsPath,
    repo_root: &FsPath,
) -> Result<(), String> {
    ensure_default_release_dir_sync(
        releases_root,
        repo_root,
        "console",
        "default",
        "apps/console/dist",
        "WEB-INIT-000",
        &["index.html"],
    )?;
    ensure_default_release_dir_sync(
        releases_root,
        repo_root,
        "widget",
        "default",
        "apps/widget/dist",
        "WIDGET-INIT-000",
        &["omnidesk.js", "chat-page.js", "chat-page.css"],
    )?;
    let faq_theme_src = if repo_root
        .join("apps/faq-portal/dist/themes/default/layout.hbs")
        .exists()
    {
        "apps/faq-portal/dist/themes/default"
    } else {
        "apps/faq-portal/themes/default"
    };
    ensure_default_release_dir_sync(
        releases_root,
        repo_root,
        "faq-portal",
        "default",
        faq_theme_src,
        "FAQ-INIT-000",
        &["layout.hbs"],
    )?;
    Ok(())
}

pub async fn initialize_default_release_dirs(state: &AppState) {
    ensure_default_release_dirs_once(state).await;
}

/// Materialize active static web releases from shared storage when this instance's
/// local RELEASES_DIR is cold (e.g. a second host or a freshly mounted volume).
pub async fn sync_active_web_releases(state: &AppState) {
    let rows = match sqlx::query(
        "SELECT target, theme_key, release_no, storage_key
         FROM web_releases
         WHERE tenant_id = $1::uuid AND is_active = TRUE AND target IN ('console','widget','faq-portal')",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(%err, "[omnidesk-releases] sync active releases query failed");
            return;
        }
    };
    let root = releases_root(state);
    for row in rows {
        let target = normalize_target(Some(&row_string(&row, "target")));
        let theme_key = match normalize_theme_key(
            &target,
            Some(
                &row_opt_string(&row, "theme_key")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "default".to_string()),
            ),
        ) {
            Ok(k) => k,
            Err(_) => continue,
        };
        let release_no = row_string(&row, "release_no");
        let storage_key = row_string(&row, "storage_key");
        let required = required_entry_for(&target);
        let target_dir = resolve_target_dir(&root, &target, &theme_key);
        let release_dir = target_dir.join(&release_no);
        let current_dir = target_dir.join("current");
        let needs_sync = !release_dir.join(required).exists()
            || !current_dir.join(required).exists()
            || {
                let meta_path = current_dir.join("release-meta.json");
                match std::fs::read_to_string(&meta_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                {
                    Some(meta) => {
                        meta.get("releaseNo")
                            .and_then(|v| v.as_str())
                            .map(|s| s != release_no.as_str())
                            .unwrap_or(true)
                    }
                    None => true,
                }
            };
        if !needs_sync {
            continue;
        }
        if !release_dir.join(required).exists() {
            let tar_buf = match storage_get_buffer(state, &storage_key).await {
                Ok(b) => b,
                Err(err) => {
                    tracing::warn!(%err, target = %target, release = %release_no, "[omnidesk-releases] active archive unavailable in storage");
                    continue;
                }
            };
            let dest = release_dir.clone();
            let req_entry = required.to_string();
            let target_c = target.clone();
            let extract = tokio::task::spawn_blocking(move || {
                validate_and_extract_release_tarball(&tar_buf, &dest, &req_entry, &target_c)
            })
            .await;
            match extract {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(?err, target = %target, release = %release_no, "[omnidesk-releases] active archive extract failed");
                    continue;
                }
                Err(err) => {
                    tracing::warn!(%err, "[omnidesk-releases] active archive extract task failed");
                    continue;
                }
            }
            let meta = json!({
                "target": target,
                "themeKey": theme_key,
                "releaseNo": release_no,
                "restoredAt": iso_utc(Utc::now()),
            });
            if let Ok(json_s) = serde_json::to_string_pretty(&meta) {
                let _ = tokio::fs::write(release_dir.join("release-meta.json"), json_s).await;
            }
        }
        let sync_target = target_dir.clone();
        let sync_release = release_no.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            sync_release_to_active_dir(&sync_target, &sync_release)
        })
        .await
        {
            tracing::warn!(%err, target = %target, release = %release_no, "[omnidesk-releases] sync active dir task failed");
        }
    }
}

async fn ensure_default_release_dirs_once(state: &AppState) {
    static INITIALIZED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let root = releases_root(state);
    let newly = {
        let set = INITIALIZED.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        if guard.contains(&root) {
            false
        } else {
            guard.insert(root.clone());
            true
        }
    };
    if !newly {
        return;
    }
    let repo = releases_repo_root();
    let root_c = root.clone();
    let result = tokio::task::spawn_blocking(move || {
        ensure_default_release_dirs_sync(&root_c, &repo)
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(%err, "[omnidesk-releases] Init default release dir warning");
        }
        Err(err) => {
            tracing::warn!(%err, "[omnidesk-releases] Init default release dir warning");
        }
    }
}

// ---------------------------------------------------------------------------
// Release DB helpers / endpoints
// ---------------------------------------------------------------------------

async fn next_release_no(state: &AppState, prefix: &str) -> Result<String, ApiError> {
    let now = Local::now();
    let ymd = format!("{:04}{:02}{:02}", now.year(), now.month(), now.day());
    let like_prefix = format!("{prefix}-{ymd}-%");
    let row = sqlx::query(
        "SELECT MAX(CAST(SPLIT_PART(release_no, '-', 3) AS INTEGER)) AS max_seq
         FROM web_releases
         WHERE release_no LIKE $1 AND SPLIT_PART(release_no, '-', 3) ~ '^[0-9]+$'",
    )
    .bind(&like_prefix)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let max_seq: i64 = row
        .map(|r| {
            let v = r.try_get::<Option<i32>, _>("max_seq").ok().flatten().unwrap_or(0);
            v as i64
        })
        .unwrap_or(0);
    let seq = max_seq + 1;
    Ok(format!("{prefix}-{ymd}-{seq:03}"))
}

async fn current_active_releases_map(state: &AppState) -> Result<Map<String, Value>, ApiError> {
    let rows = sqlx::query(
        "SELECT target, theme_key, release_no, sha256, note, git_commit, deployed_by_label, created_at
         FROM web_releases
         WHERE tenant_id = $1::uuid AND is_active = TRUE",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_all(&state.db)
    .await
    .map_err(internal)?;

    let mut map = Map::new();
    let mut faq_themes = Map::new();
    for r in rows {
        let target = row_string(&r, "target");
        let theme_key = row_opt_string(&r, "theme_key")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_string());
        let entry = json!({
            "releaseNo": row_opt_string(&r, "release_no"),
            "themeKey": theme_key,
            "sha256": row_opt_string(&r, "sha256"),
            "note": row_opt_string(&r, "note"),
            "gitCommit": row_opt_string(&r, "git_commit"),
            "deployedBy": row_opt_string(&r, "deployed_by_label"),
            "createdAt": row_iso(&r, "created_at"),
        });
        if target == "faq-portal" {
            faq_themes.insert(theme_key, entry);
        } else {
            map.insert(target, entry);
        }
    }
    map.insert("faq-portal".to_string(), Value::Object(faq_themes));
    Ok(map)
}

async fn get_current_releases(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, ApiError> {
    ensure_default_release_dirs_once(&state).await;
    let map = current_active_releases_map(&state).await?;
    Ok(Json(json!({ "active": Value::Object(map) })))
}

async fn list_faq_portal_themes(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    ensure_default_release_dirs_once(&state).await;

    let rel_rows = sqlx::query(
        "SELECT theme_key, release_no, sha256, note, deployed_by_label, created_at, is_active
         FROM web_releases
         WHERE tenant_id = $1::uuid AND target = 'faq-portal'
         ORDER BY created_at DESC",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_all(&state.db)
    .await
    .map_err(internal)?;
    let site_rows = sqlx::query(
        "SELECT id, site_key, name, faq_config_json FROM sites WHERE tenant_id = $1::uuid ORDER BY created_at ASC",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_all(&state.db)
    .await
    .map_err(internal)?;

    let faq_root = releases_root(&state).join("faq-portal");
    let mut disk_keys: Vec<String> = vec!["default".to_string()];
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert("default".to_string());
    if faq_root.exists() {
        if let Ok(read) = std::fs::read_dir(&faq_root) {
            for entry in read.flatten() {
                if let Ok(ft) = entry.file_type() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if ft.is_dir() && is_valid_theme_key(&name) && seen.insert(name.clone()) {
                        disk_keys.push(name);
                    }
                }
            }
        }
    }
    for r in &rel_rows {
        if let Some(tk) = row_opt_string(r, "theme_key") {
            if !tk.is_empty() && seen.insert(tk.clone()) {
                disk_keys.push(tk);
            }
        }
    }

    let mut items: Map<String, Value> = Map::new();
    for key in &disk_keys {
        let mut name = if key == "default" {
            "AIChat 经典帮助中心".to_string()
        } else {
            key.clone()
        };
        let mut version = "1.0.0".to_string();
        let mut description = String::new();
        let cur_dir = faq_root.join(key).join("current");
        let manifest_path = cur_dir.join("theme.json");
        if manifest_path.exists() {
            if let Ok(raw) = std::fs::read_to_string(&manifest_path) {
                if let Ok(m) = serde_json::from_str::<Value>(&raw) {
                    if let Some(v) = m.get("name") {
                        if js_truthy(Some(v)) {
                            name = js_string(Some(v));
                        }
                    }
                    if let Some(v) = m.get("version") {
                        if js_truthy(Some(v)) {
                            version = js_string(Some(v));
                        }
                    }
                    if let Some(v) = m.get("description") {
                        if js_truthy(Some(v)) {
                            description = js_string(Some(v));
                        }
                    }
                }
            }
        }
        let mut active_release_no: Option<String> = None;
        let meta_path = cur_dir.join("release-meta.json");
        if meta_path.exists() {
            if let Ok(raw) = std::fs::read_to_string(&meta_path) {
                if let Ok(meta) = serde_json::from_str::<Value>(&raw) {
                    if let Some(v) = meta.get("releaseNo") {
                        if js_truthy(Some(v)) {
                            active_release_no = Some(js_string(Some(v)));
                        }
                    }
                }
            }
        }
        items.insert(
            key.clone(),
            json!({
                "themeKey": key,
                "name": name,
                "version": version,
                "description": description,
                "activeReleaseNo": active_release_no,
                "releaseCount": 0,
                "lastNote": "",
                "lastDeployedAt": null,
                "boundSites": []
            }),
        );
    }

    for r in &rel_rows {
        let key = row_opt_string(r, "theme_key")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_string());
        let Some(Value::Object(item)) = items.get_mut(&key) else {
            continue;
        };
        let count = item
            .get("releaseCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            + 1;
        item.insert("releaseCount".into(), json!(count));
        if row_bool(r, "is_active") {
            item.insert(
                "activeReleaseNo".into(),
                json!(row_opt_string(r, "release_no")),
            );
            item.insert(
                "lastNote".into(),
                json!(row_opt_string(r, "note").unwrap_or_default()),
            );
            let deployed = row_dt(r, "created_at")
                .map(iso_utc)
                .unwrap_or_else(|| iso_utc(Utc::now()));
            item.insert("lastDeployedAt".into(), json!(deployed));
        }
    }

    for s in &site_rows {
        let cfg = s
            .try_get::<Option<Value>, _>("faq_config_json")
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let bound_key = match cfg.get("themeKey") {
            Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
            _ => "default".to_string(),
        };
        if let Some(Value::Object(item)) = items.get_mut(&bound_key) {
            let site_obj = json!({
                "id": row_uuid_string(s, "id"),
                "siteKey": row_string(s, "site_key"),
                "name": row_string(s, "name"),
            });
            if let Some(Value::Array(arr)) = item.get_mut("boundSites") {
                arr.push(site_obj);
            }
        }
    }

    let out_items: Vec<Value> = disk_keys
        .iter()
        .filter_map(|k| items.get(k).cloned())
        .collect();
    Ok(Json(json!({ "items": out_items })))
}

async fn export_faq_portal_theme_impl(
    state: &AppState,
    raw_theme: Option<&str>,
    release_no: Option<&str>,
) -> Result<Response, ApiError> {
    let theme_key = normalize_theme_key("faq-portal", raw_theme)?;
    let target_dir = resolve_target_dir(&releases_root(state), "faq-portal", &theme_key);
    let release_no = release_no.filter(|s| !s.is_empty());

    if let Some(rel_no) = release_no {
        let row = sqlx::query(
            "SELECT storage_key, release_no FROM web_releases
             WHERE tenant_id = $1::uuid AND target = 'faq-portal' AND theme_key = $2 AND release_no = $3",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(&theme_key)
        .bind(rel_no)
        .fetch_optional(&state.db)
        .await
        .map_err(internal)?;
        let Some(row) = row else {
            return Err(ApiError::NotFound(format!(
                "未找到主题 {theme_key} 的发布版本 {rel_no}"
            )));
        };
        let rel_dir = target_dir.join(row_string(&row, "release_no"));
        if !rel_dir.join("layout.hbs").exists() {
            let storage_key = row_string(&row, "storage_key");
            let buf = storage_get_buffer(state, &storage_key)
                .await
                .map_err(ApiError::Internal)?;
            return Ok(gzip_download_response(
                buf,
                &format!("faq-portal-{theme_key}-{rel_no}.tar.gz"),
            ));
        }
        let root = rel_dir.clone();
        let buf = tokio::task::spawn_blocking(move || build_release_export_tar(&root))
            .await
            .map_err(internal)??;
        return Ok(gzip_download_response(
            buf,
            &format!("faq-portal-{theme_key}-{rel_no}.tar.gz"),
        ));
    }

    let mut src_dir = target_dir.join("current");
    if !src_dir.join("layout.hbs").exists() {
        let repo_fallback = releases_repo_root()
            .join("apps/faq-portal/themes")
            .join(&theme_key);
        if repo_fallback.join("layout.hbs").exists() {
            src_dir = repo_fallback;
        } else {
            return Err(ApiError::NotFound(format!(
                "主题 {theme_key} 尚未发布，请先拉取 default 主题作为基础"
            )));
        }
    }
    let src = src_dir.clone();
    let buf = tokio::task::spawn_blocking(move || build_release_export_tar(&src))
        .await
        .map_err(internal)??;
    Ok(gzip_download_response(
        buf,
        &format!("faq-portal-{theme_key}.tar.gz"),
    ))
}

async fn export_faq_portal_theme(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    ensure_default_release_dirs_once(&state).await;
    let raw_theme = q.get("theme").map(|s| s.as_str()).unwrap_or("default");
    let release_no = q.get("releaseNo").map(|s| s.as_str());
    export_faq_portal_theme_impl(&state, Some(raw_theme), release_no).await
}

async fn export_target_bundle(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    ensure_default_release_dirs_once(&state).await;
    let raw_target = q.get("target").map(|s| s.as_str()).unwrap_or("console");
    let raw_theme = q.get("theme").map(|s| s.as_str()).unwrap_or("default");
    let release_no = q.get("releaseNo").map(|s| s.as_str());
    if raw_target == "faq-portal" {
        return export_faq_portal_theme_impl(&state, Some(raw_theme), release_no).await;
    }
    let target = if raw_target == "widget" {
        "widget"
    } else {
        "console"
    };
    let required_entry = required_entry_for(target);
    let target_dir = resolve_target_dir(&releases_root(&state), target, "default");
    let release_no = release_no.filter(|s| !s.is_empty());

    if let Some(rel_no) = release_no {
        let row = sqlx::query(
            "SELECT storage_key, release_no FROM web_releases
             WHERE tenant_id = $1::uuid AND target = $2 AND release_no = $3",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(target)
        .bind(rel_no)
        .fetch_optional(&state.db)
        .await
        .map_err(internal)?;
        let Some(row) = row else {
            return Err(ApiError::NotFound(format!(
                "未找到 {target} 的发布版本 {rel_no}"
            )));
        };
        let rel_dir = target_dir.join(row_string(&row, "release_no"));
        if !rel_dir.join(required_entry).exists() {
            let storage_key = row_string(&row, "storage_key");
            let buf = storage_get_buffer(&state, &storage_key)
                .await
                .map_err(ApiError::Internal)?;
            return Ok(gzip_download_response(
                buf,
                &format!("{target}-{rel_no}.tar.gz"),
            ));
        }
        let root = rel_dir.clone();
        let buf = tokio::task::spawn_blocking(move || build_release_export_tar(&root))
            .await
            .map_err(internal)??;
        return Ok(gzip_download_response(
            buf,
            &format!("{target}-{rel_no}.tar.gz"),
        ));
    }

    let mut src_dir = target_dir.join("current");
    if !src_dir.join(required_entry).exists() {
        let repo_fallback = releases_repo_root().join("apps").join(target).join("dist");
        if repo_fallback.join(required_entry).exists() {
            src_dir = repo_fallback;
        } else {
            return Err(ApiError::NotFound(format!(
                "目标 {target} 尚未构建或发布"
            )));
        }
    }
    let src = src_dir.clone();
    let buf = tokio::task::spawn_blocking(move || build_release_export_tar(&src))
        .await
        .map_err(internal)??;
    Ok(gzip_download_response(
        buf,
        &format!("{target}-current.tar.gz"),
    ))
}

async fn list_releases(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    ensure_default_release_dirs_once(&state).await;

    let target = q
        .get("target")
        .cloned()
        .unwrap_or_else(|| "all".to_string());
    let raw_theme = q.get("theme").cloned();

    let mut sql = String::from(
        "SELECT id, target, theme_key, release_no, sha256, storage_key, file_count, total_bytes,
                note, git_commit, is_active, deployed_by_type, deployed_by_label, created_at
         FROM web_releases WHERE tenant_id = $1::uuid",
    );
    let target_filter = matches!(
        target.as_str(),
        "console" | "widget" | "faq-portal" | "system"
    );
    let mut theme_filter: Option<String> = None;
    if target_filter {
        sql.push_str(" AND target = $2");
    }
    if target == "faq-portal" {
        if let Some(theme_raw) = raw_theme.as_deref() {
            if !theme_raw.is_empty() && theme_raw != "all" {
                let normalized = normalize_theme_key("faq-portal", Some(theme_raw))?;
                if target_filter {
                    sql.push_str(" AND theme_key = $3");
                } else {
                    sql.push_str(" AND theme_key = $2");
                }
                theme_filter = Some(normalized);
            }
        }
    }
    sql.push_str(" ORDER BY created_at DESC LIMIT 60");

    let mut query = sqlx::query(&sql).bind(DEFAULT_TENANT_ID);
    if target_filter {
        query = query.bind(target.clone());
    }
    if let Some(theme) = &theme_filter {
        query = query.bind(theme.clone());
    }
    let rows = query.fetch_all(&state.db).await.map_err(internal)?;

    let mut active_console: Option<String> = None;
    let mut active_widget: Option<String> = None;
    let mut active_faq: Option<String> = None;
    let mut active_system: Option<String> = None;
    for r in &rows {
        if !row_bool(r, "is_active") {
            continue;
        }
        let t = row_string(r, "target");
        let rel_no = row_opt_string(r, "release_no");
        match t.as_str() {
            "console" if active_console.is_none() => active_console = rel_no,
            "widget" if active_widget.is_none() => active_widget = rel_no,
            "faq-portal" if active_faq.is_none() => active_faq = rel_no,
            "system" if active_system.is_none() => active_system = rel_no,
            _ => {}
        }
    }

    let mut items: Vec<Value> = Vec::with_capacity(rows.len());
    for r in rows {
        let theme_key = row_opt_string(&r, "theme_key")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_string());
        items.push(json!({
            "id": row_uuid_string(&r, "id"),
            "target": row_string(&r, "target"),
            "themeKey": theme_key,
            "releaseNo": row_opt_string(&r, "release_no"),
            "sha256": row_opt_string(&r, "sha256"),
            "storageKey": row_opt_string(&r, "storage_key"),
            "fileCount": row_i64(&r, "file_count"),
            "totalBytes": row_i64(&r, "total_bytes"),
            "note": row_opt_string(&r, "note"),
            "gitCommit": row_opt_string(&r, "git_commit"),
            "isActive": row_bool(&r, "is_active"),
            "deployedByType": row_opt_string(&r, "deployed_by_type"),
            "deployedByLabel": row_opt_string(&r, "deployed_by_label"),
            "createdAt": row_iso(&r, "created_at"),
        }));
    }

    let active_release_no = match target.as_str() {
        "widget" => active_widget.clone(),
        "faq-portal" => active_faq.clone(),
        "system" => active_system.clone(),
        _ => active_console.clone(),
    };

    Ok(Json(json!({
        "activeReleaseNo": active_release_no,
        "activeByTarget": {
            "console": active_console,
            "widget": active_widget,
            "faq-portal": active_faq,
            "system": active_system,
        },
        "items": items,
    })))
}

struct DeployReleaseInput {
    target_raw: Option<String>,
    theme_key_raw: Option<String>,
    note_raw: Option<String>,
    sha256_raw: Option<String>,
    git_commit_raw: Option<String>,
}

async fn deploy_release_core(
    state: &AppState,
    tar_buf: Arc<Vec<u8>>,
    input: DeployReleaseInput,
    actor: Option<&Actor>,
) -> Result<Value, ApiError> {
    let target = normalize_target(input.target_raw.as_deref());
    let theme_key = normalize_theme_key(&target, input.theme_key_raw.as_deref())?;
    let lock_key = format!("{target}:{theme_key}");
    let _lock = acquire_target_lock(&lock_key)?;

    let required_entry = required_entry_for(&target);
    let note_base = match input.note_raw.as_deref() {
        Some(s) if !s.is_empty() => s,
        _ => "常规页面迭代",
    };
    let note = js_slice(&js_trim(note_base), 300);
    let computed_sha = sha256_hex(&tar_buf);
    if let Some(expected) = input.sha256_raw.as_deref().filter(|s| !s.is_empty()) {
        if expected.to_lowercase() != computed_sha.to_lowercase() {
            return Err(ApiError::BadRequest(format!(
                "发布包 SHA-256 校验不一致（期望 {expected}，实际 {computed_sha}）"
            )));
        }
    }

    let release_no = next_release_no(state, match target.as_str() {
        "widget" => "WIDGET",
        "faq-portal" => "FAQ",
        _ => "WEB",
    })
    .await?;
    let releases_root = releases_root(state);
    let target_dir = resolve_target_dir(&releases_root, &target, &theme_key);
    let release_dir = target_dir.join(&release_no);

    let extracted_res: Result<(i64, i64), ApiError> = async {
        let tar_for_extract = tar_buf.clone();
        let dest = release_dir.clone();
        let req_entry = required_entry.to_string();
        let target_c = target.clone();
        let extract = tokio::task::spawn_blocking(move || {
            validate_and_extract_release_tarball(&tar_for_extract, &dest, &req_entry, &target_c)
        })
        .await
        .map_err(internal)?;
        let extracted = extract?;
        if target == "faq-portal" {
            let dir = release_dir.clone();
            let tk = theme_key.clone();
            let errors = tokio::task::spawn_blocking(move || {
                validate_faq_theme_dir(&dir, Some(&tk))
            })
            .await
            .map_err(internal)?;
            if !errors.is_empty() {
                return Err(ApiError::BadRequest(format!(
                    "FAQ 主题模板契约与冒烟试渲染校验未通过: {}",
                    errors.join(" | ")
                )));
            }
        }
        Ok(extracted)
    }
    .await;
    let (file_count, total_bytes) = match extracted_res {
        Ok(v) => v,
        Err(err) => {
            let _ = tokio::fs::remove_dir_all(&release_dir).await;
            return Err(err);
        }
    };

    let git_commit_value = input
        .git_commit_raw
        .clone()
        .filter(|s| !s.is_empty());
    let deployed_at = iso_utc(Utc::now());
    let deployed_by = actor_label_or(actor, "cli");
    let meta = json!({
        "target": target,
        "themeKey": theme_key,
        "releaseNo": release_no,
        "sha256": computed_sha,
        "note": note,
        "gitCommit": git_commit_value,
        "fileCount": file_count,
        "totalBytes": total_bytes,
        "deployedBy": deployed_by,
        "deployedAt": deployed_at,
    });
    let meta_json = serde_json::to_string_pretty(&meta).map_err(internal)?;
    tokio::fs::write(release_dir.join("release-meta.json"), meta_json)
        .await
        .map_err(internal)?;

    let storage_key = if target == "faq-portal" {
        format!("releases/faq-portal/{theme_key}/{release_no}.tar.gz")
    } else {
        format!("releases/{target}/{release_no}.tar.gz")
    };
    if let Err(err) = storage_put_buffer(state, &storage_key, &tar_buf).await {
        tracing::warn!(%err, "[omnidesk-releases] MinIO archive failed (continuing local deploy)");
    }

    let sync_target = target_dir.clone();
    let sync_release = release_no.clone();
    tokio::task::spawn_blocking(move || {
        sync_release_to_active_dir(&sync_target, &sync_release)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;

    let prune_target = target_dir.clone();
    let active_no = release_no.clone();
    let _ = tokio::task::spawn_blocking(move || {
        prune_old_release_dirs(&prune_target, &active_no);
    })
    .await;

    // FaqPortalRenderService in Rust compiles themes per request; no cache to invalidate.

    let mut tx = state.db.begin().await.map_err(internal)?;
    let tx_res: Result<(), sqlx::Error> = async {
        sqlx::query(
            "UPDATE web_releases SET is_active = FALSE
             WHERE tenant_id = $1::uuid AND target = $2 AND theme_key = $3",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(&target)
        .bind(&theme_key)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO web_releases (
               tenant_id, target, theme_key, release_no, sha256, storage_key, file_count, total_bytes,
               note, git_commit, is_active, deployed_by_type, deployed_by_id, deployed_by_label
             ) VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, $8, $9, $10, TRUE, $11, $12, $13)",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(&target)
        .bind(&theme_key)
        .bind(&release_no)
        .bind(&computed_sha)
        .bind(&storage_key)
        .bind(file_count as i32)
        .bind(total_bytes)
        .bind(&note)
        .bind(&git_commit_value)
        .bind(actor_type_or(actor, "cli_device"))
        .bind(actor_id_or_null(actor))
        .bind(actor_label_or(actor, "cli"))
        .execute(&mut *tx)
        .await?;
        Ok(())
    }
    .await;
    match tx_res {
        Ok(()) => tx.commit().await.map_err(internal)?,
        Err(e) => {
            let _ = tx.rollback().await;
            return Err(internal(e));
        }
    }

    let audit_actor = audit_actor_of(actor);
    let target_suffix = if target == "faq-portal" {
        format!("({theme_key})")
    } else {
        String::new()
    };
    let summary = format!("发布 {target}{target_suffix} 新版本 {release_no}：{note}");
    let audit_meta = json!({
        "target": target,
        "themeKey": theme_key,
        "sha256": computed_sha,
        "fileCount": file_count,
    });
    audit::log(
        &state.db,
        audit_actor.as_ref(),
        "release.deploy",
        "web_release",
        Some(&release_no),
        &summary,
        Some(&audit_meta),
        None,
    )
    .await;

    Ok(json!({ "ok": true, "release": meta }))
}

async fn deploy_release(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    req: Request,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["web:deploy"]).await?;
    let form = read_upload_request(&state, req, MAX_RELEASE_BUNDLE_BYTES).await?;
    let Some(file) = form.file else {
        return Err(ApiError::BadRequest(
            "缺少发布包文件 (bundle)".to_string(),
        ));
    };
    ensure_default_release_dirs_once(&state).await;
    let input = DeployReleaseInput {
        target_raw: form.fields.get("target").cloned(),
        theme_key_raw: form.fields.get("themeKey").cloned(),
        note_raw: form.fields.get("note").cloned(),
        sha256_raw: form.fields.get("sha256").cloned(),
        git_commit_raw: form.fields.get("gitCommit").cloned(),
    };
    let result = deploy_release_core(&state, Arc::new(file), input, Some(&actor)).await?;
    Ok(Json(result))
}

async fn rollback_release(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(release_no): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["web:deploy"]).await?;
    ensure_default_release_dirs_once(&state).await;

    let row = sqlx::query(
        "SELECT * FROM web_releases WHERE release_no = $1 AND tenant_id = $2::uuid",
    )
    .bind(&release_no)
    .bind(DEFAULT_TENANT_ID)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(rel) = row else {
        return Err(ApiError::NotFound(format!("发布版本不存在: {release_no}")));
    };

    let target = normalize_target(Some(&row_string(&rel, "target")));
    let theme_key_raw = row_opt_string(&rel, "theme_key").unwrap_or_else(|| "default".to_string());
    let theme_key = normalize_theme_key(&target, Some(&theme_key_raw))?;
    let lock_key = format!("{target}:{theme_key}");
    let _lock = acquire_target_lock(&lock_key)?;

    let required_entry = required_entry_for(&target);
    let releases_root = releases_root(&state);
    let target_dir = resolve_target_dir(&releases_root, &target, &theme_key);
    let rel_id: Uuid = rel.try_get("id").map_err(internal)?;
    let rel_release_no = row_string(&rel, "release_no");
    let rel_sha = row_opt_string(&rel, "sha256");
    let rel_note = row_opt_string(&rel, "note");
    let rel_git = row_opt_string(&rel, "git_commit");
    let rel_storage_key = row_string(&rel, "storage_key");
    let release_dir = target_dir.join(&rel_release_no);

    if !release_dir.join(required_entry).exists() {
        let tar_buf = storage_get_buffer(&state, &rel_storage_key)
            .await
            .map_err(ApiError::Internal)?;
        let dest = release_dir.clone();
        let req_entry = required_entry.to_string();
        let target_c = target.clone();
        tokio::task::spawn_blocking(move || {
            validate_and_extract_release_tarball(&tar_buf, &dest, &req_entry, &target_c)
        })
        .await
        .map_err(internal)??;
        let meta = json!({
            "target": target,
            "themeKey": theme_key,
            "releaseNo": release_no,
            "sha256": rel_sha,
            "note": rel_note,
            "gitCommit": rel_git,
            "restoredAt": iso_utc(Utc::now()),
        });
        let meta_json = serde_json::to_string_pretty(&meta).map_err(internal)?;
        tokio::fs::write(release_dir.join("release-meta.json"), meta_json)
            .await
            .map_err(internal)?;
    }

    let sync_target = target_dir.clone();
    let sync_release = rel_release_no.clone();
    tokio::task::spawn_blocking(move || {
        sync_release_to_active_dir(&sync_target, &sync_release)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;

    let mut tx = state.db.begin().await.map_err(internal)?;
    let tx_res: Result<(), sqlx::Error> = async {
        sqlx::query(
            "UPDATE web_releases SET is_active = FALSE
             WHERE tenant_id = $1::uuid AND target = $2 AND theme_key = $3",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(&target)
        .bind(&theme_key)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE web_releases SET is_active = TRUE WHERE id = $1")
            .bind(rel_id)
            .execute(&mut *tx)
            .await?;
        Ok(())
    }
    .await;
    match tx_res {
        Ok(()) => tx.commit().await.map_err(internal)?,
        Err(e) => {
            let _ = tx.rollback().await;
            return Err(internal(e));
        }
    }

    let audit_actor = audit_actor_of(Some(&actor));
    let target_suffix = if target == "faq-portal" {
        format!("({theme_key})")
    } else {
        String::new()
    };
    let summary = format!("回滚 {target}{target_suffix} 至历史版本 {release_no}");
    let audit_meta = json!({
        "target": target,
        "themeKey": theme_key,
        "sha256": rel_sha,
    });
    audit::log(
        &state.db,
        audit_actor.as_ref(),
        "release.rollback",
        "web_release",
        Some(&release_no),
        &summary,
        Some(&audit_meta),
        None,
    )
    .await;

    Ok(Json(json!({
        "ok": true,
        "target": target,
        "themeKey": theme_key,
        "activeReleaseNo": release_no,
        "sha256": rel_sha,
        "note": rel_note,
    })))
}

/// Internal entry point used by SystemController to publish freshly built frontend directories.
async fn deploy_local_built_directory(
    state: &AppState,
    target: &str,
    theme_key: Option<&str>,
    source_dir: &FsPath,
    note: &str,
    git_commit: Option<String>,
    actor: Option<&Actor>,
) -> Result<Option<Value>, ApiError> {
    let target = target.to_string();
    normalize_theme_key(&target, theme_key)?;
    let required_entry = required_entry_for(&target);
    if !source_dir.join(required_entry).exists() {
        return Ok(None);
    }
    let src = source_dir.to_path_buf();
    let tar_buf = tokio::task::spawn_blocking(move || build_release_export_tar(&src))
        .await
        .map_err(internal)??;
    let sha = sha256_hex(&tar_buf);
    let input = DeployReleaseInput {
        target_raw: Some(target),
        theme_key_raw: theme_key.map(|s| s.to_string()),
        note_raw: Some(note.to_string()),
        sha256_raw: Some(sha),
        git_commit_raw: git_commit,
    };
    let result = deploy_release_core(state, Arc::new(tar_buf), input, actor).await?;
    Ok(Some(result))
}

// ---------------------------------------------------------------------------
// System controller helpers
// ---------------------------------------------------------------------------

fn is_forbidden_relative_path(rel_path: &str) -> bool {
    let replaced = rel_path.replace('\\', "/");
    let normalized = replaced.strip_prefix("./").unwrap_or(&replaced);
    if normalized.is_empty() {
        return false;
    }
    let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return false;
    }
    for seg in &parts {
        if EXCLUDED_DIR_NAMES.contains(seg)
            || *seg == ".DS_Store"
            || *seg == "Thumbs.db"
            || seg.starts_with("._")
        {
            return true;
        }
    }
    let base = parts[parts.len() - 1];
    let lower = base.to_lowercase();
    if (lower == ".env" || lower.starts_with(".env."))
        && lower != ".env.example"
        && lower != ".env.production.example"
    {
        return true;
    }
    if lower == "credentials.json"
        || lower.ends_with(".pyc")
        || lower.ends_with(".log")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
    {
        return true;
    }
    if parts[0] == "skills" && lower.ends_with(".zip") {
        return true;
    }
    false
}

fn collect_exportable_relative_paths(root_dir: &FsPath) -> Vec<String> {
    fn walk(root: &FsPath, rel: &str, files: &mut Vec<String>) {
        if !rel.is_empty() && is_forbidden_relative_path(rel) {
            return;
        }
        let abs = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let Ok(meta) = std::fs::symlink_metadata(&abs) else {
            return;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            return;
        }
        if ft.is_file() {
            files.push(rel.replace('\\', "/"));
            return;
        }
        if ft.is_dir() {
            if let Ok(read) = std::fs::read_dir(&abs) {
                for entry in read.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let child = if rel.is_empty() {
                        name
                    } else {
                        format!("{rel}/{name}")
                    };
                    walk(root, &child, files);
                }
            }
        }
    }

    let mut files: Vec<String> = Vec::new();
    for top in ALLOWED_TOP_ENTRIES {
        if root_dir.join(top).exists() {
            walk(root_dir, top, &mut files);
        }
    }
    files.sort();
    files
}

struct SourceSnapshot {
    file_count: i64,
    total_bytes: i64,
    sha256: String,
}

fn create_repo_source_archive_sync(
    repo_root: &FsPath,
    dest_tar_path: &FsPath,
) -> Result<SourceSnapshot, ApiError> {
    let rel_files = collect_exportable_relative_paths(repo_root);
    if rel_files.is_empty() {
        return Err(ApiError::BadRequest(
            "服务端未找到可导出的项目源码目录".to_string(),
        ));
    }
    let mut total_bytes: u64 = 0;
    for rel in &rel_files {
        let meta = std::fs::metadata(repo_root.join(rel)).map_err(internal)?;
        total_bytes += meta.len();
    }
    let bytes = build_tar_gz_files(repo_root, &rel_files, true).map_err(ApiError::Internal)?;
    std::fs::write(dest_tar_path, &bytes).map_err(internal)?;
    let sha256 = sha256_hex(&bytes);
    Ok(SourceSnapshot {
        file_count: rel_files.len() as i64,
        total_bytes: total_bytes as i64,
        sha256,
    })
}

async fn create_repo_source_archive(
    repo_root: PathBuf,
    dest_tar_path: PathBuf,
) -> Result<SourceSnapshot, ApiError> {
    tokio::task::spawn_blocking(move || {
        create_repo_source_archive_sync(&repo_root, &dest_tar_path)
    })
    .await
    .map_err(internal)?
}

async fn read_git_commit(repo_root: &FsPath) -> Option<String> {
    use std::process::Stdio;
    let output = tokio::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn next_system_release_no(state: &AppState) -> Result<String, ApiError> {
    next_release_no(state, "SYS").await
}

async fn ensure_baseline_snapshot(state: &AppState) -> Result<(), ApiError> {
    let system_dir = system_releases_dir(state);
    tokio::fs::create_dir_all(&system_dir)
        .await
        .map_err(internal)?;

    let row = sqlx::query(
        "SELECT COUNT(*)::int AS cnt FROM web_releases WHERE tenant_id = $1::uuid AND target = 'system'",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let cnt: i64 = row
        .map(|r| r.try_get::<Option<i32>, _>("cnt").ok().flatten().unwrap_or(0) as i64)
        .unwrap_or(0);
    if cnt > 0 {
        return Ok(());
    }

    let init_no = "SYS-INIT-000";
    let archive_path = system_dir.join(format!("{init_no}.tar.gz"));
    let snap = create_repo_source_archive(system_repo_root(), archive_path.clone()).await?;
    let storage_key = format!("releases/system/{init_no}.tar.gz");
    if let Ok(bytes) = tokio::fs::read(&archive_path).await {
        let _ = storage_put_buffer(state, &storage_key, &bytes).await;
    }
    let git_commit = read_git_commit(&system_repo_root()).await;
    sqlx::query(
        "INSERT INTO web_releases (
           tenant_id, target, theme_key, release_no, sha256, storage_key, file_count, total_bytes,
           note, git_commit, is_active, deployed_by_type, deployed_by_label
         ) VALUES ($1::uuid, 'system', 'default', $2, $3, $4, $5, $6, $7, $8, TRUE, 'system', 'initial-baseline')
         ON CONFLICT (release_no) DO NOTHING",
    )
    .bind(DEFAULT_TENANT_ID)
    .bind(init_no)
    .bind(&snap.sha256)
    .bind(&storage_key)
    .bind(snap.file_count as i32)
    .bind(snap.total_bytes)
    .bind("初始系统源码基线快照（供首次在线更新后回滚）")
    .bind(git_commit)
    .execute(&state.db)
    .await
    .map_err(internal)?;
    Ok(())
}

fn sync_clean_directory(src_sub_dir: &FsPath, dest_sub_dir: &FsPath) -> Result<(), String> {
    if !src_sub_dir.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(dest_sub_dir).map_err(|e| e.to_string())?;
    let mut src_entries: HashSet<String> = HashSet::new();
    let read_src = std::fs::read_dir(src_sub_dir).map_err(|e| e.to_string())?;
    for entry_res in read_src {
        let entry = entry_res.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().to_string();
        if EXCLUDED_DIR_NAMES.contains(&name.as_str()) || name == ".DS_Store" {
            continue;
        }
        src_entries.insert(name.clone());
        let s_path = entry.path();
        let d_path = dest_sub_dir.join(&name);
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            sync_clean_directory(&s_path, &d_path)?;
        } else if ft.is_file() {
            std::fs::copy(&s_path, &d_path).map_err(|e| e.to_string())?;
        }
    }
    let read_dest = std::fs::read_dir(dest_sub_dir).map_err(|e| e.to_string())?;
    for existing_res in read_dest {
        let existing = existing_res.map_err(|e| e.to_string())?;
        let name = existing.file_name().to_string_lossy().to_string();
        if EXCLUDED_DIR_NAMES.contains(&name.as_str()) {
            continue;
        }
        if name.ends_with(".zip") {
            continue;
        }
        if !src_entries.contains(&name) {
            let path = dest_sub_dir.join(&name);
            let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if meta.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    Ok(())
}

fn apply_staged_source_to_repo(stage_dir: &FsPath, repo_root: &FsPath) -> Result<(), String> {
    for top in ALLOWED_TOP_ENTRIES {
        let s_path = stage_dir.join(top);
        if !s_path.exists() {
            continue;
        }
        let meta = std::fs::symlink_metadata(&s_path).map_err(|e| e.to_string())?;
        if meta.is_file() {
            std::fs::copy(&s_path, repo_root.join(top)).map_err(|e| e.to_string())?;
        }
    }
    for rel_dir in MANAGED_DIRS {
        let s_dir = stage_dir.join(rel_dir);
        if s_dir.exists() {
            sync_clean_directory(&s_dir, &repo_root.join(rel_dir))?;
        }
    }
    for rel_file in WORKSPACE_CONFIGS {
        let s_file = stage_dir.join(rel_file);
        if s_file.exists() {
            if let Ok(meta) = std::fs::symlink_metadata(&s_file) {
                if meta.is_file() {
                    let d_file = repo_root.join(rel_file);
                    if let Some(parent) = d_file.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    std::fs::copy(&s_file, &d_file).map_err(|e| e.to_string())?;
                }
            }
        }
    }
    Ok(())
}

fn file_sha_or_none(path: &FsPath) -> Result<Option<String>, String> {
    match std::fs::metadata(path) {
        Ok(_) => {
            let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
            Ok(Some(sha256_hex(&bytes)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

async fn run_command_with_timeout(
    program: &str,
    args: &[String],
    cwd: &FsPath,
    timeout_ms: u64,
) -> (Option<i32>, String, String) {
    use std::process::Stdio;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output()).await {
        Ok(Ok(out)) => (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        ),
        _ => (None, String::new(), String::new()),
    }
}

async fn run_workspace_build(
    repo_root: &FsPath,
    prev_lock_hash: Option<&str>,
    prev_py_hash: Option<&str>,
) -> Result<(), String> {
    let cur_lock_hash = file_sha_or_none(&repo_root.join("package-lock.json"))?;
    let has_tsc = repo_root.join("node_modules/.bin/tsc").exists();
    if !repo_root.join("node_modules").exists()
        || !has_tsc
        || prev_lock_hash != cur_lock_hash.as_deref()
    {
        let args: Vec<String> = ["install", "--include=dev", "--no-audit", "--no-fund"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (code, stdout, stderr) =
            run_command_with_timeout("npm", &args, repo_root, 240_000).await;
        if code != Some(0) {
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(format!(
                "依赖安装失败 (npm install): {}",
                js_slice_last(&detail, 800)
            ));
        }
    }

    let build_args: Vec<String> = ["run", "build"].iter().map(|s| s.to_string()).collect();
    let (code, stdout, stderr) =
        run_command_with_timeout("npm", &build_args, repo_root, 240_000).await;
    if code != Some(0) {
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!(
            "服务端编译构建失败 (npm run build): {}",
            js_slice_last(&detail, 1200)
        ));
    }

    let built_cli = repo_root.join("apps/cli/dist/omnidesk.mjs");
    let skill_cli = repo_root.join("skills/omnidesk-admin/cli/omnidesk.mjs");
    if built_cli.exists() {
        if let Some(parent) = skill_cli.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::copy(&built_cli, &skill_cli).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&skill_cli, std::fs::Permissions::from_mode(0o755));
        }
    }

    let cur_py_hash = file_sha_or_none(&repo_root.join("apps/ai-engine/pyproject.toml"))?;
    let pip_bin = repo_root.join("apps/ai-engine/.venv/bin/pip");
    if prev_py_hash != cur_py_hash.as_deref() && pip_bin.exists() {
        let args: Vec<String> = vec![
            "install".to_string(),
            "-e".to_string(),
            repo_root.join("apps/ai-engine").to_string_lossy().to_string(),
            "--quiet".to_string(),
        ];
        let _ = run_command_with_timeout(
            &pip_bin.to_string_lossy(),
            &args,
            repo_root,
            180_000,
        )
        .await;
    }
    Ok(())
}

async fn apply_and_build(
    repo_root: &FsPath,
    stage_dir: &FsPath,
    prev_lock_hash: Option<String>,
    prev_py_hash: Option<String>,
) -> Result<(), String> {
    let stage = stage_dir.to_path_buf();
    let repo = repo_root.to_path_buf();
    match tokio::task::spawn_blocking(move || apply_staged_source_to_repo(&stage, &repo)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(e) => return Err(e.to_string()),
    }
    run_workspace_build(
        repo_root,
        prev_lock_hash.as_deref(),
        prev_py_hash.as_deref(),
    )
    .await
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false)
}

fn supervisor_endpoint() -> Option<(String, String)> {
    let url = std::env::var("OMNIDESK_SUPERVISOR_URL")
        .ok()
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())?;
    let token = std::env::var("OMNIDESK_SUPERVISOR_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())?;
    Some((url, token))
}

async fn supervisor_rollout(
    state: &AppState,
    release_no: &str,
    binary_path: &FsPath,
) -> Result<Value, String> {
    let Some((url, token)) = supervisor_endpoint() else {
        return Err("supervisor control endpoint not configured".to_string());
    };
    let resp = state
        .http
        .post(format!("{url}/rollout"))
        .header("x-supervisor-token", token)
        .json(&json!({
            "releaseNo": release_no,
            "binaryPath": binary_path.to_string_lossy(),
        }))
        .send()
        .await
        .map_err(|e| format!("supervisor rollout request failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "supervisor rollout failed ({status}): {}",
            js_slice_last(&text, 500)
        ));
    }
    serde_json::from_str::<Value>(&text)
        .map_err(|e| format!("invalid supervisor rollout response: {e}"))
}

async fn detect_restart_strategy() -> String {
    use std::process::Stdio;
    if supervisor_endpoint().is_some() {
        return "supervisor_blue_green".to_string();
    }
    if env_truthy("OMNIDESK_RESTART_CMD") {
        return "custom_cmd".to_string();
    }
    if env_truthy("PM2_HOME") || std::env::var_os("pm_id").is_some() {
        return "pm2".to_string();
    }
    if FsPath::new("/.dockerenv").exists() {
        return "container_supervisor".to_string();
    }
    if env_truthy("INVOCATION_ID") {
        return "systemd".to_string();
    }
    let status = tokio::process::Command::new("systemctl")
        .args(["is-active", "--quiet", "omnidesk-api"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    if let Ok(st) = status {
        if st.success() {
            return "systemd".to_string();
        }
    }
    "local_respawn".to_string()
}

fn spawn_detached_sh(script: &str, cwd: Option<&FsPath>) {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = cmd.spawn();
}

fn trigger_restart(strategy: &str, repo_root: &FsPath) -> Result<(), String> {
    use std::process::{Command, Stdio};
    if strategy == "custom_cmd" {
        if let Ok(cmd) = std::env::var("OMNIDESK_RESTART_CMD") {
            if !cmd.is_empty() {
                spawn_detached_sh(&cmd, Some(repo_root));
                return Ok(());
            }
        }
    }
    if strategy == "systemd" {
        let _ = Command::new("systemctl")
            .args(["try-restart", "omnidesk-ai-engine"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        spawn_detached_sh("sleep 0.3 && systemctl restart omnidesk-api", None);
        return Ok(());
    }
    if strategy == "pm2" {
        spawn_detached_sh("sleep 0.3 && pm2 reload all", Some(repo_root));
        return Ok(());
    }
    if strategy == "container_supervisor" {
        std::process::exit(0);
    }

    let main_entry = if repo_root.join("apps/api/dist/apps/api/src/main.js").exists() {
        repo_root.join("apps/api/dist/apps/api/src/main.js")
    } else {
        repo_root.join("apps/api/dist/main.js")
    };
    let env_file_arg = format!(
        "--env-file-if-exists={}",
        repo_root.join(".env").display()
    );
    let node_bin = std::env::var("NODE_BIN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "node".to_string());
    let api_cwd = repo_root.join("apps/api");
    let bootstrap_script = format!(
        "\n          const {{ spawn }} = require('node:child_process');\n          setTimeout(() => {{\n            const p = spawn({}, [{}, {}], {{\n              cwd: {},\n              env: process.env,\n              detached: true,\n              stdio: 'ignore'\n            }});\n            p.unref();\n          }}, 900);\n        ",
        serde_json::to_string(&node_bin).unwrap_or_else(|_| "\"node\"".into()),
        serde_json::to_string(&env_file_arg).unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(&main_entry.to_string_lossy())
            .unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(&api_cwd.to_string_lossy()).unwrap_or_else(|_| "\"\"".into()),
    );
    let _ = Command::new(&node_bin)
        .arg("-e")
        .arg(&bootstrap_script)
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    std::process::exit(0);
}

async fn schedule_graceful_restart() -> String {
    let strategy = detect_restart_strategy().await;
    let strategy_for_task = strategy.clone();
    let repo_root = system_repo_root();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(750)).await;
        if let Err(err) = trigger_restart(&strategy_for_task, &repo_root) {
            tracing::error!(%err, "[omnidesk-system] Restart trigger failed");
        }
    });
    strategy
}

async fn build_rust_system_binary(
    repo_root: &FsPath,
    release_no: &str,
) -> Result<PathBuf, String> {
    let timeout_secs: u64 = std::env::var("OMNIDESK_SYSTEM_BUILD_TIMEOUT_SEC")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    let explicit_out = std::env::var("OMNIDESK_BUILT_BINARY_PATH")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| {
            let p = PathBuf::from(s);
            if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            }
        });

    let build_res: Result<(), String> = if let Some(cmd) = std::env::var("OMNIDESK_SYSTEM_BUILD_CMD")
        .ok()
        .filter(|s| !s.is_empty())
    {
        let args: Vec<String> = vec!["-c".to_string(), cmd];
        let (code, stdout, stderr) =
            run_command_with_timeout("sh", &args, repo_root, timeout_secs * 1000).await;
        if code != Some(0) {
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Err(format!("Rust 构建命令失败: {}", js_slice_last(&detail, 1000)))
        } else {
            Ok(())
        }
    } else {
        let manifest = repo_root.join("rust/Cargo.toml");
        if !manifest.exists() {
            return Err("源码包中未找到 rust/Cargo.toml".to_string());
        }
        let args: Vec<String> = vec![
            "build".to_string(),
            "--release".to_string(),
            "--bin".to_string(),
            "omnidesk-server".to_string(),
            "--manifest-path".to_string(),
            manifest.to_string_lossy().to_string(),
        ];
        let (code, stdout, stderr) =
            run_command_with_timeout("cargo", &args, repo_root, timeout_secs * 1000).await;
        if code != Some(0) {
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Err(format!(
                "Rust 后端编译失败 (cargo build --release): {}",
                js_slice_last(&detail, 1200)
            ))
        } else {
            Ok(())
        }
    };
    build_res?;

    let built = explicit_out
        .unwrap_or_else(|| repo_root.join("rust/target/release/omnidesk-server"));
    if !built.is_file() {
        return Err(format!("构建完成但未找到二进制文件: {}", built.display()));
    }
    let _ = release_no;
    Ok(built)
}

async fn schedule_binary_restart(binary: PathBuf) -> String {
    let strategy = detect_restart_strategy().await;
    let strategy_for_task = strategy.clone();
    let repo_root = system_repo_root();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(750)).await;
        if strategy_for_task == "custom_cmd" {
            if let Ok(cmd) = std::env::var("OMNIDESK_RESTART_CMD") {
                if !cmd.is_empty() {
                    spawn_detached_sh(&cmd, Some(&repo_root));
                }
            }
            return;
        }
        if strategy_for_task == "systemd" {
            spawn_detached_sh("sleep 0.3 && systemctl restart omnidesk-api", None);
            return;
        }
        if strategy_for_task == "pm2" {
            spawn_detached_sh("sleep 0.3 && pm2 reload all", Some(&repo_root));
            return;
        }
        // local_respawn / container_supervisor fallback: hand off to the freshly installed binary.
        let pid = std::process::id();
        let script = format!(
            "sleep 0.4; kill -TERM {pid} 2>/dev/null || true; sleep 0.6; nohup '{}' --mode serve >/dev/null 2>&1 &",
            binary.to_string_lossy().replace('\'', "'\\''")
        );
        spawn_detached_sh(&script, Some(&repo_root));
    });
    strategy
}

async fn install_system_binary(
    state: &AppState,
    system_dir: &FsPath,
    release_no: &str,
    built_binary: &FsPath,
) -> Result<(PathBuf, String), ApiError> {
    let bin_dir = system_dir.join("bin").join(release_no);
    tokio::fs::create_dir_all(&bin_dir)
        .await
        .map_err(internal)?;
    let dest = bin_dir.join("omnidesk-server");
    let src = built_binary.to_path_buf();
    let dest_c = dest.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        std::fs::copy(&src, &dest_c).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dest_c, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })
    .await
    .map_err(internal)?
    .map_err(ApiError::Internal)?;
    let bytes = tokio::fs::read(&dest).await.map_err(internal)?;
    let sha = sha256_hex(&bytes);
    let storage_key = format!("releases/system/bin/{release_no}/omnidesk-server");
    if let Err(err) = storage_put_buffer(state, &storage_key, &bytes).await {
        tracing::warn!(%err, "[omnidesk-system] binary storage archive failed");
    }
    Ok((dest, sha))
}

async fn notify_ai_engine_reload(state: &AppState, restart_process: bool) {
    let ai_url = std::env::var("AI_ENGINE_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8100".to_string());
    let ai_url = ai_url.trim_end_matches('/').to_string();
    let token = std::env::var("INTERNAL_API_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_INTERNAL_API_TOKEN.to_string());
    let url = format!("{ai_url}/internal/reload");
    let _ = state
        .http
        .post(&url)
        .header("Content-Type", "application/json")
        .header("X-Internal-Token", token)
        .json(&json!({ "restartProcess": restart_process }))
        .send()
        .await;
}

fn prune_old_system_archives(system_dir: &FsPath, keep_release_no: &str) {
    let result: std::io::Result<()> = (|| {
        let mut files: Vec<(String, SystemTime)> = Vec::new();
        for entry in std::fs::read_dir(system_dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".tar.gz")
                || name == "SYS-INIT-000.tar.gz"
                || name == format!("{keep_release_no}.tar.gz")
            {
                continue;
            }
            let mtime = std::fs::metadata(entry.path())
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((name, mtime));
        }
        files.sort_by(|a, b| b.1.cmp(&a.1));
        for (name, _) in files.into_iter().skip(KEEP_LOCAL_SYSTEM_ARCHIVES) {
            let _ = std::fs::remove_file(system_dir.join(name));
        }
        Ok(())
    })();
    let _ = result;
}

fn node_version_string() -> String {
    static NODE_VERSION: OnceLock<String> = OnceLock::new();
    NODE_VERSION
        .get_or_init(|| {
            use std::process::{Command, Stdio};
            if let Ok(output) = Command::new("node")
                .arg("--version")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            {
                if output.status.success() {
                    let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if !s.is_empty() {
                        return s;
                    }
                }
            }
            format!("v{}", env!("CARGO_PKG_VERSION"))
        })
        .clone()
}

// ---------------------------------------------------------------------------
// System endpoints
// ---------------------------------------------------------------------------

async fn get_system_status(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    let repo_root = system_repo_root();

    let active_row = sqlx::query(
        "SELECT release_no, sha256, note, git_commit, deployed_by_label, created_at
         FROM web_releases
         WHERE tenant_id = $1::uuid AND target = 'system' AND is_active = TRUE
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let active_web = current_active_releases_map(&state).await?;

    let repo_git = read_git_commit(&repo_root).await;
    let git_commit_value: Value = active_row
        .as_ref()
        .and_then(|r| row_opt_string(r, "git_commit"))
        .filter(|s| !s.is_empty())
        .map(Value::String)
        .unwrap_or_else(|| match &repo_git {
            Some(s) if !s.is_empty() => Value::String(s.clone()),
            _ => Value::Null,
        });

    let active_system_release = match &active_row {
        Some(r) => json!({
            "releaseNo": row_opt_string(r, "release_no"),
            "sha256": row_opt_string(r, "sha256"),
            "note": row_opt_string(r, "note"),
            "gitCommit": row_opt_string(r, "git_commit"),
            "deployedBy": row_opt_string(r, "deployed_by_label"),
            "createdAt": row_iso(r, "created_at"),
        }),
        None => Value::Null,
    };

    let uptime = PROCESS_START
        .get()
        .map(|t| t.elapsed().as_secs_f64())
        .unwrap_or(0.0);
    let uptime_sec = uptime.round() as i64;
    let node_env = if state.cfg.node_env.is_empty() {
        "development".to_string()
    } else {
        state.cfg.node_env.clone()
    };
    let restart_strategy = detect_restart_strategy().await;

    Ok(Json(json!({
        "status": "ok",
        "service": "omnidesk-api",
        "pid": std::process::id(),
        "nodeVersion": node_version_string(),
        "uptimeSec": uptime_sec,
        "nodeEnv": node_env,
        "restartStrategy": restart_strategy,
        "repoRootAvailable": repo_root.join("package.json").exists(),
        "gitCommit": git_commit_value,
        "activeSystemRelease": active_system_release,
        "activeWebReleases": Value::Object(active_web),
    })))
}

async fn export_system_source(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["auth:admin", "web:deploy"]).await?;
    let tmp_tar = std::env::temp_dir().join(format!(
        "omnidesk-src-export-{}.tar.gz",
        Utc::now().timestamp_millis()
    ));
    let result: Result<Response, ApiError> = async {
        let snap =
            create_repo_source_archive(system_repo_root(), tmp_tar.clone()).await?;
        let commit = read_git_commit(&system_repo_root())
            .await
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "live".to_string());
        let buf = tokio::fs::read(&tmp_tar).await.map_err(internal)?;
        let audit_actor = audit_actor_of(Some(&actor));
        let summary = format!(
            "通过 CLI 导出线上完整脱敏项目源码包 ({} 文件)",
            snap.file_count
        );
        let meta = json!({
            "fileCount": snap.file_count,
            "totalBytes": snap.total_bytes,
            "sha256": snap.sha256,
        });
        audit::log(
            &state.db,
            audit_actor.as_ref(),
            "system.source.export",
            "system_source",
            Some(&commit),
            &summary,
            Some(&meta),
            None,
        )
        .await;
        let mut resp = Response::new(Body::from(buf));
        let h = resp.headers_mut();
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
        if let Ok(v) = HeaderValue::from_str(&snap.sha256) {
            h.insert("x-source-sha256", v);
        }
        if let Ok(v) = HeaderValue::from_str(&snap.file_count.to_string()) {
            h.insert("x-source-file-count", v);
        }
        if let Ok(v) = HeaderValue::from_str(&format!(
            "attachment; filename=\"omnidesk-source-{commit}.tar.gz\""
        )) {
            h.insert(CONTENT_DISPOSITION, v);
        }
        Ok(resp)
    }
    .await;
    let _ = tokio::fs::remove_file(&tmp_tar).await;
    result
}

struct SystemDeployingGuard;

impl Drop for SystemDeployingGuard {
    fn drop(&mut self) {
        SYSTEM_DEPLOYING.store(false, Ordering::SeqCst);
    }
}

async fn deploy_system_inner(
    state: &AppState,
    actor: &Actor,
    fields: HashMap<String, String>,
    file_bytes: Arc<Vec<u8>>,
    stage_dir: &FsPath,
    backup_tar: &FsPath,
) -> Result<Value, ApiError> {
    let repo_root = system_repo_root();
    let computed_sha = sha256_hex(&file_bytes);
    if let Some(expected) = fields.get("sha256").filter(|s| !s.is_empty()) {
        if expected.to_lowercase() != computed_sha.to_lowercase() {
            return Err(ApiError::BadRequest(format!(
                "系统代码包 SHA-256 校验不一致（期望 {expected}，实际 {computed_sha}）"
            )));
        }
    }

    let stage_c = stage_dir.to_path_buf();
    let tar_c = file_bytes.clone();
    let (file_count, total_bytes) = tokio::task::spawn_blocking(move || {
        validate_and_extract_source_tarball(&tar_c, &stage_c)
    })
    .await
    .map_err(internal)??;

    let system_dir = system_releases_dir(state);
    tokio::fs::create_dir_all(&system_dir)
        .await
        .map_err(internal)?;

    ensure_baseline_snapshot(state).await?;
    let _ = create_repo_source_archive(repo_root.clone(), backup_tar.to_path_buf()).await?;
    let rust_payload = stage_dir.join("rust/Cargo.toml").exists();
    let release_no = next_system_release_no(state).await?;
    let build_result: Result<Option<PathBuf>, String> = if rust_payload {
        let stage_c = stage_dir.to_path_buf();
        let repo_c = repo_root.clone();
        let apply_res = tokio::task::spawn_blocking(move || {
            apply_staged_source_to_repo(&stage_c, &repo_c)
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|res| res);
        match apply_res {
            Ok(()) => build_rust_system_binary(&repo_root, &release_no)
                .await
                .map(Some),
            Err(err) => Err(err),
        }
    } else {
        let prev_lock_hash = file_sha_or_none(&repo_root.join("package-lock.json"))
            .map_err(ApiError::Internal)?;
        let prev_py_hash = file_sha_or_none(&repo_root.join("apps/ai-engine/pyproject.toml"))
            .map_err(ApiError::Internal)?;
        apply_and_build(&repo_root, stage_dir, prev_lock_hash, prev_py_hash)
            .await
            .map(|_| None)
    };
    let built_binary = match build_result {
        Ok(v) => v,
        Err(build_err) => {
        let restore_stage = std::env::temp_dir().join(format!(
            "omnidesk-sys-restore-{}",
            Utc::now().timestamp_millis()
        ));
        let restore_res: Result<(), String> = async {
            tokio::fs::create_dir_all(&restore_stage)
                .await
                .map_err(|e| e.to_string())?;
            let backup_c = backup_tar.to_path_buf();
            let restore_c = restore_stage.clone();
            match tokio::task::spawn_blocking(move || {
                extract_tar_to_dir(&backup_c, &restore_c)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(e) => return Err(e.to_string()),
            }
            let restore_c2 = restore_stage.clone();
            let repo_c = repo_root.clone();
            match tokio::task::spawn_blocking(move || {
                apply_staged_source_to_repo(&restore_c2, &repo_c)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(e) => return Err(e.to_string()),
            }
            let args: Vec<String> = ["run", "build:api"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            let _ = run_command_with_timeout("npm", &args, &repo_root, 120_000).await;
            Ok(())
        }
        .await;
        let _ = tokio::fs::remove_dir_all(&restore_stage).await;
        if let Err(e) = restore_res {
            return Err(ApiError::Internal(e));
        }
        return Err(ApiError::BadRequest(format!(
            "系统代码更新编译失败，已自动回滚至更新前源码: {build_err}"
        )));
        }
    };
    let note_base = match fields.get("note").map(|s| s.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => "CLI 在线全栈系统代码更新",
    };
    let note = js_slice(&js_trim(note_base), 300);
    let git_commit: Option<String> = fields
        .get("gitCommit")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| None);
    let git_commit = match git_commit {
        Some(v) => Some(v),
        None => read_git_commit(&repo_root).await,
    };

    let archive_path = system_dir.join(format!("{release_no}.tar.gz"));
    tokio::fs::write(&archive_path, &*file_bytes)
        .await
        .map_err(internal)?;
    prune_old_system_archives(&system_dir, &release_no);

    let storage_key = format!("releases/system/{release_no}.tar.gz");
    let _ = storage_put_buffer(state, &storage_key, &file_bytes).await;
    let installed_binary = if let Some(bin) = built_binary.as_ref() {
        Some(install_system_binary(state, &system_dir, &release_no, bin).await?.0)
    } else {
        None
    };

    let with_web = fields
        .get("withWeb")
        .map(|v| v != "false")
        .unwrap_or(true);
    let mut synced_web: Map<String, Value> = Map::new();
    if with_web {
        let web_note = js_slice(
            &format!("随系统代码 {release_no} 同步构建发布：{note}"),
            300,
        );
        let console_rel = deploy_local_built_directory(
            state,
            "console",
            None,
            &repo_root.join("apps/console/dist"),
            &web_note,
            git_commit.clone(),
            Some(actor),
        )
        .await?;
        let widget_rel = deploy_local_built_directory(
            state,
            "widget",
            None,
            &repo_root.join("apps/widget/dist"),
            &web_note,
            git_commit.clone(),
            Some(actor),
        )
        .await?;
        let faq_built_dir = if repo_root
            .join("apps/faq-portal/dist/themes/default/layout.hbs")
            .exists()
        {
            repo_root.join("apps/faq-portal/dist/themes/default")
        } else {
            repo_root.join("apps/faq-portal/themes/default")
        };
        let faq_rel = deploy_local_built_directory(
            state,
            "faq-portal",
            Some("default"),
            &faq_built_dir,
            &web_note,
            git_commit.clone(),
            Some(actor),
        )
        .await?;
        let pick = |v: Option<Value>| -> Value {
            match v
                .as_ref()
                .and_then(|x| x.pointer("/release/releaseNo"))
                .and_then(|x| x.as_str())
            {
                Some(s) => Value::String(s.to_string()),
                None => Value::Null,
            }
        };
        synced_web.insert("console".into(), pick(console_rel));
        synced_web.insert("widget".into(), pick(widget_rel));
        synced_web.insert("faq-portal".into(), pick(faq_rel));
    }

    let should_restart = fields
        .get("restart")
        .map(|v| v != "false")
        .unwrap_or(true);
    let mut supervisor_switch: Option<Value> = None;
    if should_restart {
        if let (Some(bin), Some(_)) = (installed_binary.as_ref(), supervisor_endpoint()) {
            let res = supervisor_rollout(state, &release_no, bin)
                .await
                .map_err(|e| ApiError::Internal(format!("蓝绿发布切换失败: {e}")))?;
            tracing::info!(%release_no, ?res, "[omnidesk-system] supervisor blue/green rollout complete");
            supervisor_switch = Some(res);
        }
    }

    let mut tx = state.db.begin().await.map_err(internal)?;
    let tx_res: Result<(), sqlx::Error> = async {
        sqlx::query(
            "UPDATE web_releases SET is_active = FALSE WHERE tenant_id = $1::uuid AND target = 'system'",
        )
        .bind(DEFAULT_TENANT_ID)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO web_releases (
               tenant_id, target, theme_key, release_no, sha256, storage_key, file_count, total_bytes,
               note, git_commit, is_active, deployed_by_type, deployed_by_id, deployed_by_label
             ) VALUES ($1::uuid, 'system', 'default', $2, $3, $4, $5, $6, $7, $8, TRUE, $9, $10, $11)",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(&release_no)
        .bind(&computed_sha)
        .bind(&storage_key)
        .bind(file_count as i32)
        .bind(total_bytes)
        .bind(&note)
        .bind(&git_commit)
        .bind(actor_type_or(Some(actor), "cli_device"))
        .bind(actor_id_or_null(Some(actor)))
        .bind(actor_label_or(Some(actor), "cli"))
        .execute(&mut *tx)
        .await?;
        Ok(())
    }
    .await;
    match tx_res {
        Ok(()) => tx.commit().await.map_err(internal)?,
        Err(e) => {
            let _ = tx.rollback().await;
            return Err(internal(e));
        }
    }

    let audit_actor = audit_actor_of(Some(actor));
    let summary = format!("在线更新全栈系统代码 {release_no}：{note}");
    let audit_meta = json!({
        "sha256": computed_sha,
        "fileCount": file_count,
        "withWeb": with_web,
        "syncedWebReleases": Value::Object(synced_web.clone()),
    });
    audit::log(
        &state.db,
        audit_actor.as_ref(),
        "system.deploy",
        "system_release",
        Some(&release_no),
        &summary,
        Some(&audit_meta),
        None,
    )
    .await;

    notify_ai_engine_reload(state, should_restart).await;
    let restart_strategy = if !should_restart {
        "skipped".to_string()
    } else if supervisor_switch.is_some() {
        "supervisor_blue_green".to_string()
    } else if let Some(bin) = installed_binary.clone() {
        schedule_binary_restart(bin).await
    } else {
        schedule_graceful_restart().await
    };

    let deployed_at = iso_utc(Utc::now());
    Ok(json!({
        "ok": true,
        "release": {
            "target": "system",
            "releaseNo": release_no,
            "sha256": computed_sha,
            "fileCount": file_count,
            "totalBytes": total_bytes,
            "note": note,
            "gitCommit": git_commit,
            "deployedBy": actor_label_or(Some(actor), "cli"),
            "deployedAt": deployed_at,
        },
        "syncedWebReleases": Value::Object(synced_web),
        "restarting": should_restart,
        "restartStrategy": restart_strategy,
    }))
}

async fn deploy_system_code(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    req: Request,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["auth:admin", "web:deploy"]).await?;
    let form = read_upload_request(&state, req, MAX_SYSTEM_BUNDLE_BYTES).await?;
    let Some(file) = form.file else {
        return Err(ApiError::BadRequest(
            "缺少系统代码包 (bundle)".to_string(),
        ));
    };
    if SYSTEM_DEPLOYING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(ApiError::BadRequest(
            "服务端正在执行另一项系统代码发布或回滚，请稍后重试".to_string(),
        ));
    }
    let guard = SystemDeployingGuard;
    let ts = Utc::now().timestamp_millis();
    let stage_dir = std::env::temp_dir().join(format!("omnidesk-sys-stage-{ts}"));
    let backup_tar = std::env::temp_dir().join(format!("omnidesk-sys-prebackup-{ts}.tar.gz"));

    let result = deploy_system_inner(
        &state,
        &actor,
        form.fields,
        Arc::new(file),
        &stage_dir,
        &backup_tar,
    )
    .await;
    drop(guard);
    let _ = tokio::fs::remove_dir_all(&stage_dir).await;
    let _ = tokio::fs::remove_file(&backup_tar).await;
    Ok(Json(result?))
}

async fn rollback_system_code(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(release_no): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["auth:admin", "web:deploy"]).await?;

    let mut with_web = true;
    let mut should_restart = true;
    if !body.is_empty() {
        let parsed: Value = serde_json::from_slice(&body)
            .map_err(|_| ApiError::BadRequest("Invalid JSON body".to_string()))?;
        if let Value::Object(obj) = parsed {
            if matches!(obj.get("withWeb"), Some(Value::Bool(false))) {
                with_web = false;
            }
            if matches!(obj.get("restart"), Some(Value::Bool(false))) {
                should_restart = false;
            }
        }
    }

    if SYSTEM_DEPLOYING.load(Ordering::SeqCst) {
        return Err(ApiError::BadRequest(
            "服务端正在执行另一项系统代码发布或回滚，请稍后重试".to_string(),
        ));
    }
    let row = sqlx::query(
        "SELECT * FROM web_releases WHERE tenant_id = $1::uuid AND target = 'system' AND release_no = $2",
    )
    .bind(DEFAULT_TENANT_ID)
    .bind(&release_no)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(rel) = row else {
        return Err(ApiError::NotFound(format!(
            "系统发布版本不存在: {release_no}"
        )));
    };

    if SYSTEM_DEPLOYING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(ApiError::BadRequest(
            "服务端正在执行另一项系统代码发布或回滚，请稍后重试".to_string(),
        ));
    }
    let guard = SystemDeployingGuard;
    let rel_id: Uuid = rel.try_get("id").map_err(internal)?;
    let rel_sha = row_opt_string(&rel, "sha256");
    let rel_note = row_opt_string(&rel, "note");
    let rel_git = row_opt_string(&rel, "git_commit");
    let rel_storage_key = row_string(&rel, "storage_key");

    let stage_dir = std::env::temp_dir().join(format!(
        "omnidesk-sys-rb-{}",
        Utc::now().timestamp_millis()
    ));
    let result: Result<Value, ApiError> = async {
        let repo_root = system_repo_root();
        let system_dir = system_releases_dir(&state);
        tokio::fs::create_dir_all(&system_dir)
            .await
            .map_err(internal)?;

        // Fast path: releases built by the Rust blue/green pipeline carry an installed binary.
        // Rolling back reuses that binary directly (no rebuild), giving sub-second switching.
        let bin_local = system_dir
            .join("bin")
            .join(&release_no)
            .join("omnidesk-server");
        if !bin_local.exists() {
            let bin_storage_key = format!("releases/system/bin/{release_no}/omnidesk-server");
            if let Ok(bytes) = storage_get_buffer(&state, &bin_storage_key).await {
                if let Some(parent) = bin_local.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(internal)?;
                }
                tokio::fs::write(&bin_local, &bytes).await.map_err(internal)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &bin_local,
                        std::fs::Permissions::from_mode(0o755),
                    );
                }
            }
        }
        if bin_local.exists() {
            let mut restart_strategy = "skipped".to_string();
            if should_restart {
                if supervisor_endpoint().is_some() {
                    let res = supervisor_rollout(&state, &release_no, &bin_local)
                        .await
                        .map_err(|e| ApiError::Internal(format!("蓝绿回滚切换失败: {e}")))?;
                    tracing::info!(%release_no, ?res, "[omnidesk-system] supervisor rollback rollout complete");
                    restart_strategy = "supervisor_blue_green".to_string();
                } else {
                    restart_strategy = schedule_binary_restart(bin_local.clone()).await;
                }
            }

            let mut tx = state.db.begin().await.map_err(internal)?;
            let tx_res: Result<(), sqlx::Error> = async {
                sqlx::query(
                    "UPDATE web_releases SET is_active = FALSE WHERE tenant_id = $1::uuid AND target = 'system'",
                )
                .bind(DEFAULT_TENANT_ID)
                .execute(&mut *tx)
                .await?;
                sqlx::query("UPDATE web_releases SET is_active = TRUE WHERE id = $1")
                    .bind(rel_id)
                    .execute(&mut *tx)
                    .await?;
                Ok(())
            }
            .await;
            match tx_res {
                Ok(()) => tx.commit().await.map_err(internal)?,
                Err(e) => {
                    let _ = tx.rollback().await;
                    return Err(internal(e));
                }
            }

            let audit_actor = audit_actor_of(Some(&actor));
            let summary = format!("回滚服务端全栈系统代码至 {release_no}");
            audit::log(
                &state.db,
                audit_actor.as_ref(),
                "system.rollback",
                "system_release",
                Some(&release_no),
                &summary,
                None,
                None,
            )
            .await;

            notify_ai_engine_reload(&state, should_restart).await;
            return Ok(json!({
                "ok": true,
                "target": "system",
                "activeReleaseNo": release_no,
                "sha256": rel_sha,
                "note": rel_note,
                "restarting": should_restart,
                "restartStrategy": restart_strategy,
            }));
        }

        let local_archive = system_dir.join(format!("{release_no}.tar.gz"));
        let tar_buf = if local_archive.exists() {
            tokio::fs::read(&local_archive).await.map_err(internal)?
        } else {
            storage_get_buffer(&state, &rel_storage_key)
                .await
                .map_err(ApiError::Internal)?
        };

        let stage_c = stage_dir.clone();
        tokio::task::spawn_blocking(move || {
            validate_and_extract_source_tarball(&tar_buf, &stage_c)
        })
        .await
        .map_err(internal)??;

        let prev_lock_hash = file_sha_or_none(&repo_root.join("package-lock.json"))
            .map_err(ApiError::Internal)?;
        let prev_py_hash = file_sha_or_none(&repo_root.join("apps/ai-engine/pyproject.toml"))
            .map_err(ApiError::Internal)?;
        apply_and_build(&repo_root, &stage_dir, prev_lock_hash, prev_py_hash)
            .await
            .map_err(ApiError::Internal)?;

        if with_web {
            let rb_note = format!("随系统代码回滚至 {release_no} 同步恢复");
            let _ = deploy_local_built_directory(
                &state,
                "console",
                None,
                &repo_root.join("apps/console/dist"),
                &rb_note,
                rel_git.clone(),
                Some(&actor),
            )
            .await?;
            let _ = deploy_local_built_directory(
                &state,
                "widget",
                None,
                &repo_root.join("apps/widget/dist"),
                &rb_note,
                rel_git.clone(),
                Some(&actor),
            )
            .await?;
        }

        let mut tx = state.db.begin().await.map_err(internal)?;
        let tx_res: Result<(), sqlx::Error> = async {
            sqlx::query(
                "UPDATE web_releases SET is_active = FALSE WHERE tenant_id = $1::uuid AND target = 'system'",
            )
            .bind(DEFAULT_TENANT_ID)
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE web_releases SET is_active = TRUE WHERE id = $1")
                .bind(rel_id)
                .execute(&mut *tx)
                .await?;
            Ok(())
        }
        .await;
        match tx_res {
            Ok(()) => tx.commit().await.map_err(internal)?,
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(internal(e));
            }
        }

        let audit_actor = audit_actor_of(Some(&actor));
        let summary = format!("回滚服务端全栈系统代码至 {release_no}");
        audit::log(
            &state.db,
            audit_actor.as_ref(),
            "system.rollback",
            "system_release",
            Some(&release_no),
            &summary,
            None,
            None,
        )
        .await;

        notify_ai_engine_reload(&state, should_restart).await;
        let restart_strategy = if should_restart {
            schedule_graceful_restart().await
        } else {
            "skipped".to_string()
        };

        Ok(json!({
            "ok": true,
            "target": "system",
            "activeReleaseNo": release_no,
            "sha256": rel_sha,
            "note": rel_note,
            "restarting": should_restart,
            "restartStrategy": restart_strategy,
        }))
    }
    .await;
    drop(guard);
    let _ = tokio::fs::remove_dir_all(&stage_dir).await;
    Ok(Json(result?))
}
