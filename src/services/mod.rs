pub mod bark;
pub mod icloud;

use crate::{config::MeshConfig, config::ServiceStatusReport, mcp::MyMeshServer};
use rmcp::handler::server::router::tool::ToolRouter;

/// Collects runtime status reports across all personal internet service connectors
/// compiled into MyMesh.
pub fn collect_service_statuses(config: &MeshConfig) -> Vec<ServiceStatusReport> {
    vec![
        icloud::status_report(&config.icloud),
        bark::status_report(&config.bark),
    ]
}

/// Dynamically merges tool routers for all configured personal internet services.
/// Unconfigured providers are omitted from `tools/list` to save LLM context tokens
/// and prevent accidental calls.
pub fn register_enabled_service_routers(
    router: &mut ToolRouter<MyMeshServer>,
    config: &MeshConfig,
) {
    if config.icloud.is_configured() {
        router.merge(MyMeshServer::icloud_tool_router());
    }
    if config.bark.is_configured() {
        router.merge(MyMeshServer::bark_tool_router());
    }
}
