mod admin_core;
mod admin_aiops;
mod admin_sites;
mod admin_dashboard;
mod admin_knowledge;
mod admin_faq;
mod admin_conversations;
mod admin_releases;
mod admin_misc;
mod ai_chat;
mod ai_faq;
mod ai_gateway;
mod ai_health;
mod ai_lead_cleaner;
mod ai_rag;
mod ai_tools;
mod ai_runtime;
mod audit;
mod auth;
mod auth_api;
mod chat_page;
mod chat_page_config;
mod chat_page_render;
mod cli_auth;
mod config;
mod crypto;
mod crypto_gate;
mod db;
mod documents;
mod error;
mod faq_engine;
mod faq_markdown;
mod faq_portal;
mod faq_portal_config;
mod faq_public;
mod health;
mod jobs_queue;
mod knowledge;
mod leads;
mod marketing_defaults;
mod migrate;
mod parity;
mod prompts;
mod realtime;
mod redis_client;
mod site_assets;
mod site_origin;
mod state;
mod storage;
mod supervisor;
mod unconverted;
mod util;
mod validation;
mod widget;
mod widget_stream;
mod widget_lead;
mod widget_sync;

use axum::http::{HeaderName, Method, Request, StatusCode};
use axum::routing::{get, patch, post};
use axum::extract::Request as AxumRequest;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::{Json, Router};
use clap::{Parser, ValueEnum};
use config::Config;
use error::ApiError;
use serde_json::{json, Value};
use state::AppState;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::{DefaultOnRequest, DefaultOnResponse, TraceLayer};
use tracing::Level;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// HTTP API server
    Serve,
    /// Durable job queue worker
    Worker,
    /// Blue/green process supervisor (PID1 in production Compose)
    Supervisor,
    /// Run database migrations + default bootstrap and exit
    Migrate,
    /// Cross-language crypto interop gate helper (Node <-> Python <-> Rust)
    CryptoGate,
    /// Verification helper: run prepareChatSession from stdin JSON
    SessionParity,
    /// Verification helper: consume a handoff ticket from stdin JSON
    TicketConsume,
    /// Verification helper: run AI gateway actions from stdin JSON (task 3.1 parity)
    GatewayProbe,
}

#[derive(Debug, Parser)]
#[command(name = "omnidesk-server", version, about = "AIChat Rust backend")]
struct Args {
    #[arg(long, value_enum, default_value_t = Mode::Serve)]
    mode: Mode,
}

async fn healthz() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "omnidesk-server",
        "mode": "serve"
    }))
}

async fn fallback_not_found(req: Request<axum::body::Body>) -> ApiError {
    ApiError::NotFound(format!(
        "Cannot {} {}",
        req.method(),
        req.uri().path()
    ))
}


/// Mirrors NestJS default HTTP status semantics for controller routes:
/// `@Post` returns 201 on success unless the handler writes the response
/// directly (only `/api/v1/widget/chat/stream` sets 200 explicitly here).
async fn nest_post_status(req: AxumRequest, next: Next) -> Response {
    let is_post = req.method() == Method::POST && req.uri().path().starts_with("/api/");
    let explicit_200 = req.uri().path() == "/api/v1/widget/chat/stream";
    let mut resp = next.run(req).await;
    if is_post && !explicit_200 && resp.status() == StatusCode::OK {
        *resp.status_mut() = StatusCode::CREATED;
    }
    resp
}


static SELF_SHUTDOWN_TX: OnceLock<tokio::sync::watch::Sender<bool>> = OnceLock::new();

/// Requests this process to stop accepting new connections and drain in-flight ones.
pub fn trigger_graceful_shutdown() {
    if let Some(tx) = SELF_SHUTDOWN_TX.get() {
        let _ = tx.send(true);
    } else {
        std::process::exit(0);
    }
}

pub fn schedule_self_graceful_shutdown(delay_ms: u64) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        trigger_graceful_shutdown();
    });
}

fn bind_api_listener(addr: &str) -> std::io::Result<tokio::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock_addr: SocketAddr = addr.parse().map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("invalid bind addr: {e}"))
    })?;
    let domain = if sock_addr.is_ipv4() { Domain::IPV4 } else { Domain::IPV6 };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&sock_addr.into())?;
    socket.listen(1024)?;
    let std_listener: std::net::TcpListener = socket.into();
    tokio::net::TcpListener::from_std(std_listener)
}

fn write_ready_file() {
    let Ok(path) = std::env::var("OMNIDESK_READY_FILE") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    if let Some(parent) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = json!({
        "pid": std::process::id(),
        "releaseNo": std::env::var("OMNIDESK_RELEASE_NO").unwrap_or_else(|_| "BOOT-INIT".to_string()),
        "slot": std::env::var("OMNIDESK_SLOT").unwrap_or_else(|_| "blue".to_string()),
        "startedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    let tmp = format!("{path}.tmp-{}", std::process::id());
    if std::fs::write(&tmp, body.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

async fn wait_os_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn build_router(state: Arc<AppState>) -> Router {
    let x_request_id = HeaderName::from_static("x-request-id");
    Router::new()
        .merge(admin_core::router())
        .merge(admin_aiops::router())
        .merge(admin_sites::router())
        .merge(admin_dashboard::router())
        .merge(admin_knowledge::router())
        .merge(admin_faq::router())
        .merge(admin_conversations::router())
        .merge(admin_releases::router())
        .merge(admin_misc::router())
        .route("/healthz", get(healthz))
        .route("/health", get(ai_runtime::ai_engine_health))
        .route("/ws", get(realtime::ws_handler))
        .route("/api/health", get(health::api_health))
        .route("/api/v1/auth/login", post(auth_api::login))
        .route("/api/v1/auth/logout", post(auth_api::logout))
        .route("/api/v1/auth/me", get(auth_api::me))
        .route("/api/v1/auth/password", patch(auth_api::change_password))
        .route("/api/v1/cli/pair/start", post(cli_auth::pair_start))
        .route("/api/v1/cli/pair/poll", post(cli_auth::pair_poll))
        .route("/api/v1/cli/pair/pending", get(cli_auth::pair_pending))
        .route("/api/v1/cli/pair/{code}", get(cli_auth::pair_get))
        .route("/api/v1/cli/pair/{code}/approve", post(cli_auth::pair_approve))
        .route("/api/v1/cli/pair/{code}/reject", post(cli_auth::pair_reject))
        .route("/api/v1/cli/devices", get(cli_auth::list_devices))
        .route("/api/v1/cli/devices/{id}/revoke", post(cli_auth::revoke_device))
        .route("/api/v1/widget/chat/stream", post(widget_stream::chat_stream_handler))
        .route("/api/v1/widget/lead", post(widget_lead::submit_lead_handler))
        .route("/api/v1/knowledge/search", post(knowledge::knowledge_search_handler))
        .route("/faq", get(faq_public::render_global_home))
        .route("/faq/list", get(faq_public::render_global_list))
        .route("/faq/category/{category}", get(faq_public::render_global_category))
        .route("/faq/tag/{tag}", get(faq_public::render_global_tag))
        .route("/faq/p/{slug}", get(faq_public::render_legacy_detail))
        .route("/faq/site/{site_key}", get(faq_public::render_site_home))
        .route("/faq/site/{site_key}/list", get(faq_public::render_site_list))
        .route("/faq/site/{site_key}/category/{category}", get(faq_public::render_site_category))
        .route("/faq/site/{site_key}/tag/{tag}", get(faq_public::render_site_tag))
        .route("/faq/site/{site_key}/p/{slug}", get(faq_public::render_site_detail))
        .route("/faq/site/{site_key}/sitemap.xml", get(faq_public::render_site_sitemap))
        .route("/sitemap-faq.xml", get(faq_public::render_global_sitemap))
        .route("/_portal", get(faq_public::portal_dispatch))
        .route("/_portal/{*path}", get(faq_public::portal_dispatch))
        .route("/api/v1/public/faqs", get(faq_public::list_public_faqs))
        .route("/api/v1/public/faqs/{slug}/feedback", post(faq_public::submit_public_feedback))
        .route("/api/v1/public/faq-domain/allow-tls", get(faq_public::allow_tls))
        .route("/api/v1/public/custom-domain/allow-tls", get(faq_public::allow_tls))
        .route("/chat/{site_key}", get(chat_page_render::render_platform_chat_page))
        .route("/v1/runtime/cache/invalidate", post(ai_runtime::invalidate_cache))
        .route("/v1/documents/parse", post(documents::parse_document_handler))
        .route("/v1/documents/chunk", post(documents::chunk_document_handler))
        .route("/internal/reload", post(ai_runtime::internal_reload))
        .route("/v1/runtime/test-provider", post(ai_runtime::test_provider))
        .route("/v1/runtime/fetch-models", post(ai_runtime::fetch_models))
        .route("/v1/runtime/test-embedding", post(ai_runtime::test_embedding))
        .route("/v1/embeddings", post(ai_runtime::create_embeddings))
        .route("/v1/rag/search", post(ai_runtime::rag_search))
        .route("/v1/chat/respond", post(ai_chat::chat_respond_handler))
        .route("/v1/chat/stream", post(ai_chat::chat_stream_handler))
        .route("/v1/prompts/test", post(ai_chat::prompt_test_handler))
        .route("/v1/leads/clean", post(ai_lead_cleaner::clean_lead_handler))
        .route("/v1/faq/analyze", post(ai_faq::faq_analyze_handler))
        .route("/v1/faq/generate-from-source", post(ai_faq::faq_generate_handler))
        .route("/v1/faq/mine-from-conversations", post(ai_faq::faq_mine_handler))
        .route("/v1/copilot/suggest", post(ai_tools::copilot_suggest_handler))
        .route("/v1/analyze/conversation", post(ai_tools::analyze_conversation_handler))
        .route(
            "/api/v1/public/site-assets/{site_id}/{filename}",
            get(site_assets::get_public_brand_asset),
        )
        .route(
            "/api/v1/widget/handoff-ticket",
            post(widget_sync::create_handoff_ticket_handler),
        )
        .route(
            "/api/v1/widget/conversations/{id}/messages",
            get(widget_sync::sync_conversation_messages_handler),
        )
        .fallback(fallback_not_found)
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &Request<_>| {
                let request_id = req
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-");
                tracing::info_span!(
                    "http",
                    method = %req.method(),
                    path = %req.uri().path(),
                    request_id = %request_id
                )
            })
            .on_request(DefaultOnRequest::new().level(Level::INFO))
            .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        .layer(PropagateRequestIdLayer::new(x_request_id.clone()))
        .layer(SetRequestIdLayer::new(x_request_id, MakeRequestUuid))
        .layer(middleware::from_fn(nest_post_status))
        .layer(axum::extract::DefaultBodyLimit::max(110 * 1024 * 1024))
        .layer(CatchPanicLayer::new())
        .with_state(state)
}

async fn run_migrate(cfg: &Config) -> Result<migrate::MigrateReport, Box<dyn std::error::Error>> {
    let pool = db::create_pool(&cfg.database_url)?;
    let report = migrate::run_migrate(&pool, cfg).await?;
    tracing::info!(message = %report.message, "database migrations complete");
    pool.close().await;
    Ok(report)
}

async fn run_serve(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    let pool = db::create_pool(&cfg.database_url)?;
    // Mirror apps/api main.ts: run the idempotent bootstrap on startup.
    match migrate::run_migrate(&pool, &cfg).await {
        Ok(report) => tracing::info!(message = %report.message, "database bootstrap complete"),
        Err(err) => {
            tracing::error!(%err, "database bootstrap failed at startup");
            return Err(err.into());
        }
    }
    let redis = match redis_client::create_manager(&cfg.redis_url).await {
        Ok(conn) => Some(conn),
        Err(err) => {
            tracing::warn!(%err, "redis initial connection failed; /api/health will report redis=error");
            None
        }
    };
    let http = reqwest::Client::new();
    let resolver = Arc::new(ai_gateway::RuntimeResolver::from_config(pool.clone(), &cfg));
    let ai = Arc::new(ai_gateway::ProviderGateway::new(
        resolver,
        pool.clone(),
        http.clone(),
    ));
    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        db: pool,
        redis,
        http,
        ai,
    });

    // Start realtime hub (native WS + Redis Pub/Sub fan-out).
    realtime::start(&cfg.redis_url);
    // Mirror ReleasesController.onModuleInit(): seed default release directories.
    admin_releases::initialize_default_release_dirs(&state).await;
    // Materialize active static releases from shared storage (multi-instance consistency).
    admin_releases::sync_active_web_releases(&state).await;
    let sync_state = state.clone();
    tokio::spawn(async move {
        let secs = std::env::var("RELEASES_SYNC_INTERVAL_SEC")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(2);
        if secs == 0 {
            return;
        }
        let mut ticker = tokio::time::interval(Duration::from_secs(secs));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            admin_releases::sync_active_web_releases(&sync_state).await;
        }
    });
    let app = build_router(state);
    let addr = format!("{}:{}", cfg.api_host, cfg.api_port);
    let listener = bind_api_listener(&addr)?;
    write_ready_file();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let _ = SELF_SHUTDOWN_TX.set(shutdown_tx.clone());
    tokio::spawn(async move {
        wait_os_shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });
    let drain_secs = std::env::var("OMNIDESK_DRAIN_TIMEOUT_SEC")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(120);
    let mut drain_rx = shutdown_rx.clone();
    tokio::spawn(async move {
        while !*drain_rx.borrow() {
            if drain_rx.changed().await.is_err() {
                return;
            }
        }
        tracing::info!(drain_secs, "graceful shutdown: draining in-flight connections");
        tokio::time::sleep(Duration::from_secs(drain_secs)).await;
        tracing::warn!("drain timeout reached; exiting process");
        std::process::exit(0);
    });
    tracing::info!(%addr, "omnidesk-server listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let mut rx = shutdown_rx;
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await?;
    Ok(())
}

async fn run_worker(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    let pool = db::create_pool(&cfg.database_url)?;
    let redis = match redis_client::create_manager(&cfg.redis_url).await {
        Ok(conn) => Some(conn),
        Err(err) => {
            tracing::warn!(%err, "redis initial connection failed in worker; realtime fan-out degraded");
            None
        }
    };
    let http = reqwest::Client::new();
    let resolver = Arc::new(ai_gateway::RuntimeResolver::from_config(pool.clone(), &cfg));
    let ai = Arc::new(ai_gateway::ProviderGateway::new(
        resolver,
        pool.clone(),
        http.clone(),
    ));
    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        db: pool,
        redis,
        http,
        ai,
    });
    realtime::start(&cfg.redis_url);

    // Migration gate: keep the new consumer idle while the legacy in-process runner
    // is still authoritative, unless explicitly enabled.
    let consumer_enabled = std::env::var("JOB_QUEUE_CONSUMER_ENABLED")
        .ok()
        .map(|v| !matches!(v.to_lowercase().as_str(), "false" | "0" | "no" | "off"))
        .unwrap_or(true);
    if !consumer_enabled {
        tracing::info!("async job consumer disabled via JOB_QUEUE_CONSUMER_ENABLED; idling until shutdown");
        tokio::signal::ctrl_c().await?;
        return Ok(());
    }

    let loop_fut = jobs_queue::run_worker_loop(&state);
    tokio::pin!(loop_fut);
    tokio::select! {
        res = &mut loop_fut => { res?; }
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("omnidesk-server worker shutting down");
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[omnidesk-server] Fatal startup error: {err}");
            std::process::exit(1);
        }
    };

    match args.mode {
        Mode::Serve => run_serve(cfg).await,
        Mode::Worker => run_worker(cfg).await,
        Mode::Supervisor => supervisor::run_supervisor(cfg).await,
        Mode::Migrate => run_migrate(&cfg).await.map(|_| ()).map_err(|e| e.into()),
        Mode::CryptoGate => {
            crypto_gate::run()?;
            Ok(())
        }
        Mode::SessionParity => parity::run_session_parity().await,
        Mode::TicketConsume => parity::run_ticket_consume().await,
        Mode::GatewayProbe => parity::run_gateway_probe().await,
    }
}
