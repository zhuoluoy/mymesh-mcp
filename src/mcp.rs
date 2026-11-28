use crate::{
    config::MeshConfig, remotes::RemoteMcpHub, services::register_enabled_service_routers,
};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::{
        router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters,
    },
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetPromptRequestParams, GetPromptResponse, Implementation, ListPromptsResult,
        ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities, ServerConfig, Tool,
    },
    schemars::{self, JsonSchema},
    service::RequestContext,
    tool, tool_router,
};
use serde::Deserialize;
use std::{collections::HashSet, sync::Arc};

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct RefreshRemotesRequest {
    /// 可选：指定要单独刷新的远端子 MCP `id`（不填则刷新全部已启用的子 MCP）
    #[serde(default)]
    pub remote_id: Option<String>,
}

#[derive(Clone)]
pub struct MyMeshServer {
    pub(crate) config: Arc<MeshConfig>,
    pub(crate) remote_hub: Arc<RemoteMcpHub>,
    tool_router: ToolRouter<Self>,
    local_tool_names: Arc<HashSet<String>>,
}

impl MyMeshServer {
    pub fn new(config: Arc<MeshConfig>, remote_hub: Arc<RemoteMcpHub>) -> Self {
        let mut tool_router = Self::core_tool_router();
        if remote_hub.has_enabled_remotes() {
            tool_router.merge(Self::remote_mgmt_tool_router());
        }
        register_enabled_service_routers(&mut tool_router, &config);

        let local_tool_names: HashSet<String> = tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.into_owned())
            .collect();

        Self {
            config,
            remote_hub,
            tool_router,
            local_tool_names: Arc::new(local_tool_names),
        }
    }

    pub fn local_tool_names(&self) -> HashSet<String> {
        (*self.local_tool_names).clone()
    }
}

#[tool_router(router = core_tool_router)]
impl MyMeshServer {
    #[tool(
        description = "查看 MyMesh 个人互联网服务网格的运行状态、默认时区、本地原生服务以及各远端子 MCP 的连接与工具挂载状态。",
        annotations(
            title = "MyMesh: 查看服务网格状态",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn mymesh_status(&self) -> Result<CallToolResult, McpError> {
        let native_services = self.config.service_statuses();
        let enabled_native = native_services.iter().filter(|s| s.enabled).count();
        let remote_mcps = self.remote_hub.status_reports().await;
        let connected_remotes = remote_mcps.iter().filter(|r| r.connected).count();

        let payload = serde_json::json!({
            "name": "MyMesh",
            "package": env!("CARGO_PKG_NAME"),
            "version": env!("CARGO_PKG_VERSION"),
            "default_timezone": self.config.default_timezone.name(),
            "native_services": {
                "enabled_count": enabled_native,
                "total_count": native_services.len(),
                "items": native_services,
            },
            "remote_mcps": {
                "connected_count": connected_remotes,
                "configured_count": remote_mcps.len(),
                "items": remote_mcps,
            }
        });
        let json =
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }
}

#[tool_router(router = remote_mgmt_tool_router)]
impl MyMeshServer {
    #[tool(
        description = "强制重新连接并刷新指定（或全部）远端子 MCP Server 的 Tools / Prompts / Resources 目录缓存。",
        annotations(
            title = "MyMesh: 刷新远端子 MCP 目录缓存",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn mymesh_refresh_remotes(
        &self,
        Parameters(req): Parameters<RefreshRemotesRequest>,
    ) -> Result<CallToolResult, McpError> {
        match self
            .remote_hub
            .force_refresh(req.remote_id.as_deref(), &self.local_tool_names)
            .await
        {
            Ok(reports) => {
                let json = serde_json::to_string_pretty(&reports)
                    .unwrap_or_else(|_| format!("{reports:?}"));
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(err)])),
        }
    }
}

impl ServerHandler for MyMeshServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = if self.remote_hub.has_enabled_remotes() {
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .build()
        } else {
            ServerCapabilities::builder().enable_tools().build()
        };

        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("mymesh", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "MyMesh — 个人互联网服务统一网格 MCP（支持本地原生服务与任意远端 Sub-MCP 联邦挂载）。所有工具与 Prompt 按 `<provider>_<action>` 命名，远端资源采用 `mymesh://<id>/<uri>` 命名空间。可调用 `mymesh_status` 查看全部接入服务状态。",
            )
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_router
            .get(name)
            .cloned()
            .or_else(|| self.remote_hub.get_cached_tool(name))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = self.tool_router.list_all();
        if self.remote_hub.has_enabled_remotes() {
            let mut remote_tools = self.remote_hub.list_tools(&self.local_tool_names).await;
            tools.append(&mut remote_tools);
            tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if self.tool_router.has_route(request.name.as_ref()) {
            let tcc = ToolCallContext::new(self, request, context);
            return self.tool_router.call(tcc).await;
        }
        self.remote_hub
            .call_tool(request, &self.local_tool_names)
            .await
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        if !self.remote_hub.has_enabled_remotes() {
            return Err(McpError::method_not_found::<
                rmcp::model::ListPromptsRequestMethod,
            >());
        }
        let prompts = self.remote_hub.list_prompts(&self.local_tool_names).await;
        Ok(ListPromptsResult::with_all_items(prompts))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        if !self.remote_hub.has_enabled_remotes() {
            return Err(McpError::method_not_found::<
                rmcp::model::GetPromptRequestMethod,
            >());
        }
        self.remote_hub
            .get_prompt(request, &self.local_tool_names)
            .await
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        if !self.remote_hub.has_enabled_remotes() {
            return Err(McpError::method_not_found::<
                rmcp::model::ListResourcesRequestMethod,
            >());
        }
        let resources = self.remote_hub.list_resources(&self.local_tool_names).await;
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        if !self.remote_hub.has_enabled_remotes() {
            return Err(McpError::method_not_found::<
                rmcp::model::ListResourceTemplatesRequestMethod,
            >());
        }
        let templates = self
            .remote_hub
            .list_resource_templates(&self.local_tool_names)
            .await;
        Ok(ListResourceTemplatesResult::with_all_items(templates))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if !self.remote_hub.has_enabled_remotes() {
            return Err(McpError::method_not_found::<
                rmcp::model::ReadResourceRequestMethod,
            >());
        }
        self.remote_hub
            .read_resource(request, &self.local_tool_names)
            .await
    }
}
