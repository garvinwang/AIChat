//! Static release assets (console / widget / FAQ portal themes).
//!
//! Releases are produced by CI as versioned artifacts and switched into
//! `<RELEASES_DIR>/<target>/current` (read-only). This module only:
//! - materializes the bundled default artifacts on first start (empty volume),
//! - exposes the authenticated FAQ theme directory (`GET /api/v1/faq/themes`).
//!
//! There is no HTTP API for deploying or pairing CLI devices.

use crate::auth::{client_ip, require_auth};
use crate::error::ApiError;
use crate::state::AppState;
use crate::util::{iso_utc, js_slice, js_string, js_truthy};
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use serde_json::{json, Map, Value};
use sqlx::Row;
use std::collections::HashSet;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::net::SocketAddr;

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/v1/faq/themes", get(list_faq_themes))
}

fn internal<E: std::fmt::Display>(e: E) -> ApiError {
    ApiError::Internal(e.to_string())
}

fn js_trim(s: &str) -> String {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
        .to_string()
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

fn releases_root(state: &AppState) -> PathBuf {
    let raw = state.cfg.releases_dir.as_str();
    if raw.is_empty() {
        return releases_repo_root().join("data/releases");
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        releases_repo_root().join(p)
    }
}

fn resolve_target_dir(releases_root: &FsPath, target: &str, theme_key: &str) -> PathBuf {
    if target == "faq-portal" {
        releases_root.join("faq-portal").join(theme_key)
    } else {
        releases_root.join(target)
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
        return Ok(());
    }
    if !src_dist.join(primary_entry).exists() {
        return Ok(());
    }
    // Never touch an existing `current` (CI-managed); only materialize on empty volume.
    if current_dir.exists() {
        return Ok(());
    }
    let init_dir = target_dir.join(init_release_no);
    if !init_dir.join(primary_entry).exists() {
        copy_dir_recursive(&src_dist, &init_dir).map_err(|e| e.to_string())?;
        let meta = json!({
            "target": target,
            "themeKey": theme_key,
            "releaseNo": init_release_no,
            "note": "Initial bundled artifact",
            "deployedAt": iso_utc(Utc::now()),
        });
        std::fs::write(
            init_dir.join("release-meta.json"),
            serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
    }
    copy_dir_recursive(&init_dir, &current_dir).map_err(|e| e.to_string())?;
    Ok(())
}

fn ensure_default_release_dirs_sync(releases_root: &FsPath, repo_root: &FsPath) -> Result<(), String> {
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
        &["smart.js", "chat-page.js", "chat-page.css"],
    )?;
    ensure_default_release_dir_sync(
        releases_root,
        repo_root,
        "site",
        "default",
        "apps/site/dist",
        "SITE-INIT-000",
        &["index.html"],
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

/// Materialize bundled default artifacts when this instance's RELEASES_DIR is cold
/// (e.g. an empty data volume on first start). Existing `current` dirs are never touched.
pub async fn initialize_default_release_dirs(state: &AppState) {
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
    let result = tokio::task::spawn_blocking(move || ensure_default_release_dirs_sync(&root_c, &repo)).await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!(%err, "[smart-releases] init default release dir warning"),
        Err(err) => tracing::warn!(%err, "[smart-releases] init default release dir warning"),
    }
}

/// GET /api/v1/faq/themes — authenticated read (any role with `read`); metadata only.
async fn list_faq_themes(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["read"], &ip).await?;
    initialize_default_release_dirs(&state).await;

    let faq_root = releases_root(&state).join("faq-portal");
    let mut disk_keys: Vec<String> = vec!["default".to_string()];
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert("default".to_string());
    if faq_root.exists() {
        if let Ok(read) = std::fs::read_dir(&faq_root) {
            for entry in read.flatten() {
                if let Ok(ft) = entry.file_type() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if ft.is_dir()
                        && crate::faq_portal_config::is_valid_theme_key(&name)
                        && seen.insert(name.clone())
                    {
                        disk_keys.push(name);
                    }
                }
            }
        }
    }

    let site_rows = sqlx::query(
        "SELECT id, site_key, name, faq_config_json FROM sites WHERE tenant_id = $1::uuid ORDER BY created_at ASC",
    )
    .bind(actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal)?;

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
        let mut last_note = String::new();
        let mut last_deployed_at: Option<String> = None;
        let meta_path = cur_dir.join("release-meta.json");
        if meta_path.exists() {
            if let Ok(raw) = std::fs::read_to_string(&meta_path) {
                if let Ok(meta) = serde_json::from_str::<Value>(&raw) {
                    if let Some(v) = meta.get("releaseNo") {
                        if js_truthy(Some(v)) {
                            active_release_no = Some(js_string(Some(v)));
                        }
                    }
                    if let Some(v) = meta.get("note") {
                        if js_truthy(Some(v)) {
                            last_note = js_slice(&js_string(Some(v)), 200);
                        }
                    }
                    if let Some(v) = meta.get("deployedAt") {
                        if js_truthy(Some(v)) {
                            last_deployed_at = Some(js_string(Some(v)));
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
                "releaseCount": if active_release_no.is_some() { 1 } else { 0 },
                "lastNote": last_note,
                "lastDeployedAt": last_deployed_at,
                "boundSites": [],
            }),
        );
    }

    for s in &site_rows {
        let cfg = s
            .try_get::<Option<Value>, _>("faq_config_json")
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let bound_key = match cfg.get("themeKey") {
            Some(v) if js_truthy(Some(v)) => js_trim(&js_string(Some(v))),
            _ => "default".to_string(),
        };
        let bound_key = if bound_key.is_empty() { "default".to_string() } else { bound_key };
        if let Some(Value::Object(item)) = items.get_mut(&bound_key) {
            let site_obj = json!({
                "id": s.try_get::<uuid::Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
                "siteKey": s.try_get::<String, _>("site_key").unwrap_or_default(),
                "name": s.try_get::<String, _>("name").unwrap_or_default(),
            });
            if let Some(Value::Array(arr)) = item.get_mut("boundSites") {
                arr.push(site_obj);
            }
        }
    }

    let out_items: Vec<Value> = disk_keys.iter().filter_map(|k| items.get(k).cloned()).collect();
    Ok(Json(json!({ "items": out_items })))
}
