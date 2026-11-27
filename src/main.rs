use mymesh_mcp::{
    config::MeshConfig, init_runtime_env, mcp::MyMeshServer, run_http_server,
};
use rmcp::{ServiceExt, transport::stdio};
use std::{env, sync::Arc};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let use_stdio = env::args().any(|a| a == "--stdio")
        || env::var("MYMESH_TRANSPORT")
            .or_else(|_| env::var("MCP_TRANSPORT"))
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("stdio"));

    init_runtime_env(use_stdio);

    let config = Arc::new(
        MeshConfig::from_env().map_err(|e| anyhow::anyhow!("Configuration error: {e}"))?,
    );

    let enabled = config.enabled_service_names();
    if enabled.is_empty() {
        tracing::warn!(
            "No personal service credentials configured yet; only `mymesh_status` will be exposed until a provider (e.g. ICLOUD_USERNAME + ICLOUD_PASSWORD or MYMESH_CONFIG_JSON) is set."
        );
    } else {
        tracing::info!(?enabled, "Enabled MyMesh service providers");
    }

    if use_stdio {
        tracing::info!("Starting MyMesh MCP in stdio transport mode");
        let service = MyMeshServer::new(config).serve(stdio()).await?;
        service.waiting().await?;
        return Ok(());
    }

    run_http_server(config).await
}
