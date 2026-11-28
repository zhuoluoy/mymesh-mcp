use mymesh_mcp::{build_mesh_server, config::MeshConfig, init_runtime_env, run_http_server};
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
    let enabled_remotes = config.enabled_remote_ids();
    if enabled.is_empty() && enabled_remotes.is_empty() {
        tracing::warn!(
            "No native service or remote MCP configured yet; only `mymesh_status` will be exposed until credentials or `remotes` are configured."
        );
    } else {
        tracing::info!(
            native_services = ?enabled,
            remote_mcps = ?enabled_remotes,
            "Initialized MyMesh configuration"
        );
    }

    if use_stdio {
        tracing::info!("Starting MyMesh MCP in stdio transport mode");
        let server = build_mesh_server(config).map_err(|e| anyhow::anyhow!(e))?;
        let service = server.serve(stdio()).await?;
        service.waiting().await?;
        return Ok(());
    }

    run_http_server(config).await
}
