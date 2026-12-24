//! Port of the public brand-asset endpoint from apps/api/src/modules/site-assets.controller.ts
//! (GET /api/v1/public/site-assets/:siteId/:filename).

use crate::error::ApiError;
use crate::state::AppState;
use crate::storage::{join_key, resolve_root};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use fancy_regex::Regex;
use std::sync::Arc;

fn content_type_by_filename(filename: &str) -> &'static str {
    let lower = filename.to_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else {
        "application/octet-stream"
    }
}

fn not_found() -> ApiError {
    ApiError::NotFound("Asset not found".to_string())
}

pub async fn get_public_brand_asset(
    State(state): State<Arc<AppState>>,
    Path((site_id, filename)): Path<(String, String)>,
) -> Response {
    let uuid_re =
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").expect("regex");
    let file_re = Regex::new(
        r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.(png|jpg|jpeg|webp|gif|ico)$",
    )
    .expect("regex");
    if !uuid_re.is_match(&site_id).unwrap_or(false) || !file_re.is_match(&filename).unwrap_or(false) {
        return not_found().into_response();
    }
    let root = resolve_root(&state.cfg.storage_dir);
    let key = format!("sites/{site_id}/brand/{filename}");
    let Ok(abs) = join_key(&root, &key) else {
        return not_found().into_response();
    };
    match tokio::fs::read(&abs).await {
        Ok(buf) => {
            let mut resp = Response::new(Body::from(buf));
            *resp.status_mut() = StatusCode::OK;
            let h = resp.headers_mut();
            h.insert(
                CONTENT_TYPE,
                HeaderValue::from_static(content_type_by_filename(&filename)),
            );
            h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
            h.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=604800, immutable"),
            );
            resp
        }
        Err(_) => not_found().into_response(),
    }
}
