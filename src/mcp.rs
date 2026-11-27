use crate::{config::MeshConfig, services::register_enabled_service_routers};
use rmcp::{
    ErrorData as McpError, ServerHandler,
    handler::server::router::tool::ToolRouter,
    model::{CallToolResult, ContentBlock},
    tool, tool_handler, tool_router,
};
use std::sync::Arc;

#[derive(Clone)]
pub struct MyMeshServer {
    pub(crate) config: Arc<MeshConfig>,
    tool_router: ToolRouter<Self>,
}

impl MyMeshServer {
    pub fn new(config: Arc<MeshConfig>) -> Self {
        let mut tool_router = Self::core_tool_router();
        register_enabled_service_routers(&mut tool_router, &config);
        Self {
            config,
            tool_router,
        }
    }
}

#[tool_router(router = core_tool_router)]
impl MyMeshServer {
    #[tool(
        description = "查看 MyMesh 个人互联网服务网格的运行状态、默认时区，以及各厂商服务（如 iCloud 等）的启用情况与已挂载工具列表。",
        annotations(
            title = "MyMesh: 查看服务网格状态",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn mymesh_status(&self) -> Result<CallToolResult, McpError> {
        let services = self.config.service_statuses();
        let enabled_count = services.iter().filter(|s| s.enabled).count();
        let payload = serde_json::json!({
            "name": "MyMesh",
            "package": env!("CARGO_PKG_NAME"),
            "version": env!("CARGO_PKG_VERSION"),
            "default_timezone": self.config.default_timezone.name(),
            "enabled_services_count": enabled_count,
            "total_registered_services": services.len(),
            "services": services,
        });
        let json =
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "mymesh",
    instructions = "MyMesh — 个人互联网服务统一网格 MCP。所有工具按 `<provider>_<action>` 命名（例如 `icloud_add_family_event`），且仅暴露已完成凭证配置的服务工具。可随时调用 `mymesh_status` 查看当前已接入与待配置的个人服务状态。"
)]
impl ServerHandler for MyMeshServer {}
