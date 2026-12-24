use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use thiserror::Error;

/// Unified API error with a NestJS-compatible JSON body: `{ "statusCode": N, "message": "..." }`
/// or, for NestJS `new XxxException({ code, message })`, the object as-is `{ "code", "message" }`.
#[derive(Debug, Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    TooManyRequests(String),
    #[error("{0}")]
    Internal(String),
    #[error("{message}")]
    Coded {
        status: StatusCode,
        code: String,
        message: String,
    },
    #[error("raw error")]
    Raw {
        status: StatusCode,
        body: serde_json::Value,
    },
}

impl ApiError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            ApiError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ApiError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            ApiError::Forbidden(_) => StatusCode::FORBIDDEN,
            ApiError::NotFound(_) => StatusCode::NOT_FOUND,
            ApiError::TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
            ApiError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::Coded { status, .. } => *status,
            ApiError::Raw { status, .. } => *status,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let body = match &self {
            ApiError::Coded { code, message, .. } => json!({
                "code": code,
                "message": message,
            }),
            ApiError::Raw { body, .. } => body.clone(),
            _ => {
                let description = match &self {
                    ApiError::BadRequest(_) => Some("Bad Request"),
                    ApiError::Unauthorized(_) => Some("Unauthorized"),
                    ApiError::Forbidden(_) => Some("Forbidden"),
                    ApiError::NotFound(_) => Some("Not Found"),
                    _ => None,
                };
                let message = match &self {
                    ApiError::Internal(detail) => {
                        tracing::error!(%detail, "internal server error");
                        "Internal server error".to_string()
                    }
                    other => other.to_string(),
                };
                match description {
                    Some(error) => json!({
                        "statusCode": status.as_u16(),
                        "message": message,
                        "error": error,
                    }),
                    None => json!({
                        "statusCode": status.as_u16(),
                        "message": message,
                    }),
                }
            }
        };
        (status, Json(body)).into_response()
    }
}
