use crate::config::Config;
use redis::aio::ConnectionManager;
use sqlx::PgPool;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Config,
    pub db: PgPool,
    pub redis: Option<ConnectionManager>,
    pub http: reqwest::Client,
}
