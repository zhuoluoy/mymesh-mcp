pub mod config;
pub mod mcp;
pub mod oauth;
pub mod remotes;
pub mod services;

use crate::{
    config::MeshConfig,
    mcp::MyMeshServer,
    oauth::{OAuthEngine, constant_time_str_eq},
    remotes::RemoteMcpHub,
};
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
        oauth_enabled = config.oauth.enabled,
        default_timezone = %config.default_timezone,
        "MyMesh MCP Streamable HTTP server listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown_token))
        .await?;

    tracing::info!("MyMesh server shut down gracefully");
    Ok(())
}

#[derive(Clone)]
struct AppAuthState {
    config: Arc<MeshConfig>,
    oauth: Option<Arc<OAuthEngine>>,
}

/// Builds the Axum router serving:
/// - `GET /` and `GET /health`: Cloud Run startup/liveness probe & service mesh summary
/// - `/.well-known/*` & `/oauth/*`: Optional stateless OAuth 2.1 discovery & authorization endpoints
/// - `/mcp`: MCP Streamable HTTP endpoint (supporting static Bearer token and OAuth 2.1 tokens)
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

    let oauth_engine = if config.oauth.enabled {
        Some(Arc::new(OAuthEngine::new(config.oauth.clone())?))
    } else {
        None
    };

    let template_server = build_mesh_server(config.clone())?;
    let health_hub = template_server.remote_hub.clone();

    let mcp_service = StreamableHttpService::new(
        move || Ok(template_server.clone()),
        Arc::new(LocalSessionManager::default()),
        mcp_http_config,
    );

    let auth_state = AppAuthState {
        config: config.clone(),
        oauth: oauth_engine.clone(),
    };

    let mcp_router = Router::new()
        .fallback_service(mcp_service)
        .layer(middleware::from_fn_with_state(
            auth_state,
            mcp_auth_middleware,
        ));

    let health_config = config.clone();
    let mut router = Router::new()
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
        .nest("/mcp", mcp_router);

    if let Some(engine) = oauth_engine {
        router = router.merge(oauth::build_oauth_router(engine));
    }

    Ok(router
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
        "oauth_enabled": config.oauth.enabled,
        "default_timezone": config.default_timezone.name(),
        "enabled_services": config.enabled_service_names(),
        "services": config.service_statuses(),
        "remote_mcps": remote_reports,
    }))
}

async fn mcp_auth_middleware(
    State(auth_state): State<AppAuthState>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    if auth_state.config.auth_token.is_none() && auth_state.oauth.is_none() {
        return next.run(request).await;
    }

    let provided = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
        .map(str::trim);

    if let Some(token) = provided {
        if let Some(expected_token) = auth_state.config.auth_token.as_deref()
            && constant_time_str_eq(token, expected_token)
        {
            return next.run(request).await;
        }
        if let Some(engine) = &auth_state.oauth
            && engine.verify_access_token(token)
        {
            return next.run(request).await;
        }
    }

    let www_auth = match &auth_state.oauth {
        Some(engine) => {
            let origin = engine.resolve_public_origin(&headers);
            format!(
                "Bearer realm=\"mymesh-mcp\", resource_metadata=\"{origin}/.well-known/oauth-protected-resource/mcp\""
            )
        }
        None => "Bearer realm=\"mymesh-mcp\"".to_string(),
    };

    (
        StatusCode::UNAUTHORIZED,
        [(axum::http::header::WWW_AUTHENTICATE, www_auth)],
        Json(serde_json::json!({
            "error": "Unauthorized: missing or invalid Bearer / OAuth access token"
        })),
    )
        .into_response()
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
