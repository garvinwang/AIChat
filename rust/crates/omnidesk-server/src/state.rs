use crate::ai_gateway::ProviderGateway;
use crate::config::Config;
use redis::aio::ConnectionManager;
use sqlx::PgPool;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Config,
    pub db: PgPool,
    pub redis: Option<ConnectionManager>,
    pub http: reqwest::Client,
    pub ai: Arc<ProviderGateway>,
}
