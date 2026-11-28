pub mod config;
pub mod mcp;
pub mod remotes;
pub mod services;

use crate::{config::MeshConfig, mcp::MyMeshServer, remotes::RemoteMcpHub};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::{env, net::SocketAddr, sync::Arc};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn init_runtime_env(use_stdio: bool) {
    let _ = dotenvy::dotenv();
    install_crypto_provider();

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,rmcp=info"));

    let use_json = env::var("K_SERVICE").is_ok()
        || env::var("LOG_FORMAT")
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("json"));

    if use_stdio {
        tracing_subscriber::registry()
            .with(env_filter)
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .init();
    } else if use_json {
        tracing_subscriber::registry()
            .with(env_filter)
            .with(tracing_subscriber::fmt::layer().json())
            .init();
    } else {
        tracing_subscriber::registry()
            .with(env_filter)
            .with(tracing_subscriber::fmt::layer())
            .init();
    }
}

pub fn build_mesh_server(config: Arc<MeshConfig>) -> Result<MyMeshServer, String> {
    let remote_hub = Arc::new(RemoteMcpHub::new(config.remotes.clone())?);
    let server = MyMeshServer::new(config, remote_hub.clone());
    remote_hub.spawn_background_warmup(server.local_tool_names());
    Ok(server)
}

pub async fn run_http_server(config: Arc<MeshConfig>) -> anyhow::Result<()> {
    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    let shutdown_token = CancellationToken::new();
    let enabled = config.enabled_service_names();
    let enabled_remotes = config.enabled_remote_ids();
    let app = build_http_router(config.clone(), shutdown_token.child_token())
        .map_err(|e| anyhow::anyhow!(e))?;

    let listener = TcpListener::bind(addr).await?;
    tracing::info!(
        listen_addr = %addr,
        mcp_endpoint = %format!("http://{addr}/mcp"),
        health_endpoint = %format!("http://{addr}/health"),
        enabled_services = ?enabled,
        enabled_remotes = ?enabled_remotes,
        stateful = config.stateful_sessions,
        auth_enabled = config.auth_token.is_some(),
        default_timezone = %config.default_timezone,
        "MyMesh MCP Streamable HTTP server listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown_token))
        .await?;

    tracing::info!("MyMesh server shut down gracefully");
    Ok(())
}

/// Builds the Axum router serving:
/// - `GET /` and `GET /health`: Cloud Run startup/liveness probe & service mesh summary
/// - `/mcp`: MCP Streamable HTTP endpoint (with optional Bearer token protection)
pub fn build_http_router(
    config: Arc<MeshConfig>,
    cancellation_token: CancellationToken,
) -> Result<Router, String> {
    let mut mcp_http_config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(config.stateful_sessions)
        .with_json_response(!config.stateful_sessions)
        .with_cancellation_token(cancellation_token);

    if config.allowed_hosts.is_empty() {
        mcp_http_config = mcp_http_config.disable_allowed_hosts();
    } else {
        mcp_http_config = mcp_http_config.with_allowed_hosts(config.allowed_hosts.clone());
    }

    let template_server = build_mesh_server(config.clone())?;
    let health_hub = template_server.remote_hub.clone();

    let mcp_service = StreamableHttpService::new(
        move || Ok(template_server.clone()),
        Arc::new(LocalSessionManager::default()),
        mcp_http_config,
    );

    let mcp_router = Router::new()
        .fallback_service(mcp_service)
        .layer(middleware::from_fn_with_state(
            config.clone(),
            bearer_auth_middleware,
        ));

    let health_config = config.clone();
    Ok(Router::new()
        .route(
            "/",
            get({
                let cfg = health_config.clone();
                let hub = health_hub.clone();
                move || health_handler(cfg, hub)
            }),
        )
        .route(
            "/health",
            get(move || health_handler(health_config, health_hub)),
        )
        .nest("/mcp", mcp_router)
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http()))
}

async fn health_handler(
    config: Arc<MeshConfig>,
    remote_hub: Arc<RemoteMcpHub>,
) -> impl IntoResponse {
    let remote_reports = remote_hub.status_reports().await;
    Json(serde_json::json!({
        "status": "ok",
        "service": "mymesh-mcp",
        "brand": "MyMesh",
        "version": env!("CARGO_PKG_VERSION"),
        "mcp_endpoint": "/mcp",
        "default_timezone": config.default_timezone.name(),
        "enabled_services": config.enabled_service_names(),
        "services": config.service_statuses(),
        "remote_mcps": remote_reports,
    }))
}

async fn bearer_auth_middleware(
    State(config): State<Arc<MeshConfig>>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected_token) = config.auth_token.as_deref() else {
        return next.run(request).await;
    };

    let provided = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
        .map(str::trim);

    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), expected_token.as_bytes()) => {
            next.run(request).await
        }
        _ => (
            StatusCode::UNAUTHORIZED,
            [(
                axum::http::header::WWW_AUTHENTICATE,
                "Bearer realm=\"mymesh-mcp\"",
            )],
            Json(serde_json::json!({
                "error": "Unauthorized: missing or invalid Bearer token"
            })),
        )
            .into_response(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn shutdown_signal(token: CancellationToken) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("Shutdown signal received, draining connections...");
    token.cancel();
}
