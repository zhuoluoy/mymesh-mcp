use axum::{
    Router,
    extract::Request,
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use chrono_tz::Asia::Shanghai;
use mymesh_mcp::{
    build_http_router,
    config::{BarkConfig, ICloudConfig, MeshConfig, OAuthConfig},
    install_crypto_provider,
    remotes::{RemoteAuthConfig, RemoteMcpConfig},
};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetPromptRequestParams, GetPromptResponse, GetPromptResult, Implementation,
        ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
        PaginatedRequestParams, Prompt, PromptArgument, PromptMessage, ReadResourceRequestParams,
        ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
        Role, ServerCapabilities, ServerConfig, Tool,
    },
    object,
    schemars::{self, JsonSchema},
    service::RequestContext,
    tool, tool_router,
    transport::{
        streamable_http_client::{
            StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        },
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchNotesArgs {
    query: String,
}

/// Mock upstream Remote Sub-MCP server ("notes") exposing Tools, Prompts, Resources, and ResourceTemplates.
#[derive(Clone)]
struct MockNotesSubMcp {
    expose_extra_tool: Arc<AtomicBool>,
    tool_router: rmcp::handler::server::router::tool::ToolRouter<Self>,
}

impl MockNotesSubMcp {
    fn new(expose_extra_tool: Arc<AtomicBool>) -> Self {
        Self {
            expose_extra_tool,
            tool_router: Self::notes_router(),
        }
    }
}

#[tool_router(router = notes_router)]
impl MockNotesSubMcp {
    #[tool(description = "Search personal notes by keyword")]
    async fn search_notes(
        &self,
        Parameters(args): Parameters<SearchNotesArgs>,
    ) -> Result<CallToolResult, McpError> {
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Found note matching `{}`: Rust MCP Federation works!",
            args.query
        ))]))
    }

    #[tool(description = "Already prefixed tool to test smart deduplication")]
    async fn notes_ping(&self) -> Result<CallToolResult, McpError> {
        Ok(CallToolResult::success(vec![ContentBlock::text(
            "notes_pong",
        )]))
    }

    #[tool(description = "Dangerous tool that should be filtered out by exclude_tools")]
    async fn delete_all_notes(&self) -> Result<CallToolResult, McpError> {
        Ok(CallToolResult::success(vec![ContentBlock::text("deleted")]))
    }
}

impl ServerHandler for MockNotesSubMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("mock-notes-mcp", "1.0.0"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = self.tool_router.list_all();
        if self.expose_extra_tool.load(Ordering::SeqCst) {
            let schema = serde_json::json!({ "type": "object", "properties": {} });
            tools.push(Tool::new(
                "export_markdown",
                "Dynamically added export tool",
                Arc::new(schema.as_object().unwrap().clone()),
            ));
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if request.name == "export_markdown" {
            return Ok(CallToolResult::success(vec![ContentBlock::text("# Exported Note")]).into());
        }
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompt = Prompt::new(
            "daily_digest",
            Some("Generate daily note digest"),
            Some(vec![PromptArgument::new("topic").with_required(true)]),
        );
        Ok(ListPromptsResult::with_all_items(vec![prompt]))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        if request.name != "daily_digest" {
            return Err(McpError::invalid_params("unknown prompt", None));
        }
        let topic = request
            .arguments
            .as_ref()
            .and_then(|m| m.get("topic"))
            .and_then(|v| v.as_str())
            .unwrap_or("general");

        let msg = PromptMessage::new_text(Role::User, format!("Summarize notes about: {topic}"));
        let res = GetPromptResult::new(vec![msg]);
        Ok(GetPromptResponse::Complete(res))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let r = Resource::new("note://2026/welcome.md", "welcome")
            .with_description("Welcome note")
            .with_mime_type("text/markdown");
        Ok(ListResourcesResult::with_all_items(vec![r]))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let tpl = ResourceTemplate::new("note://2026/{slug}.md", "note_by_slug")
            .with_description("Read any 2026 note by slug");
        Ok(ListResourceTemplatesResult::with_all_items(vec![tpl]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let body = format!("Content of upstream resource `{}`", request.uri);
        let contents = ResourceContents::text(body, request.uri).with_mime_type("text/markdown");
        Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
            vec![contents],
        )))
    }
}

async fn require_upstream_headers(headers: HeaderMap, req: Request, next: Next) -> Response {
    let auth_ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some("Bearer upstream-notes-secret");
    let custom_ok =
        headers.get("x-workspace-id").and_then(|v| v.to_str().ok()) == Some("ws-personal-42");

    if !auth_ok || !custom_ok {
        return (
            StatusCode::UNAUTHORIZED,
            "Missing upstream Bearer token or x-workspace-id header",
        )
            .into_response();
    }
    next.run(req).await
}

#[tokio::test]
async fn test_remote_sub_mcp_federation_tools_prompts_resources_and_fault_isolation() {
    install_crypto_provider();

    // 1. Start upstream "notes" Remote MCP server
    let expose_extra_tool = Arc::new(AtomicBool::new(false));
    let sub_ct = CancellationToken::new();
    let sub_http_cfg = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .disable_allowed_hosts()
        .with_cancellation_token(sub_ct.child_token());

    let extra_flag = expose_extra_tool.clone();
    let sub_mcp_service = StreamableHttpService::new(
        move || Ok(MockNotesSubMcp::new(extra_flag.clone())),
        Arc::new(LocalSessionManager::default()),
        sub_http_cfg,
    );

    let sub_router = Router::new()
        .nest_service("/mcp", sub_mcp_service)
        .layer(middleware::from_fn(require_upstream_headers));

    let sub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sub_addr = sub_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(sub_listener, sub_router).await.unwrap();
    });

    // Reserve and immediately drop a port to simulate an unreachable/offline Sub-MCP
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };

    // Set environment variables tested by `${ENV_VAR}` interpolation
    // SAFETY: test-scoped unique env variable names
    unsafe {
        std::env::set_var("TEST_MYMESH_NOTES_TOKEN", "upstream-notes-secret");
        std::env::set_var("TEST_MYMESH_WORKSPACE_ID", "ws-personal-42");
    }

    let mut custom_headers = BTreeMap::new();
    custom_headers.insert(
        "x-workspace-id".to_string(),
        "${TEST_MYMESH_WORKSPACE_ID}".to_string(),
    );

    // 2. Start MyMesh Gateway mounting both `notes` (healthy) and `broken` (offline)
    let mesh_config = Arc::new(MeshConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        default_timezone: Shanghai,
        auth_token: Some("gateway-master-token".to_string()),
        allowed_hosts: vec![],
        stateful_sessions: false,
        oauth: OAuthConfig::default(),
        icloud: ICloudConfig::default(),
        bark: BarkConfig::default(),
        remotes: vec![
            RemoteMcpConfig {
                id: "notes".to_string(),
                display_name: Some("Personal Notes".to_string()),
                url: format!("http://{sub_addr}/mcp"),
                enabled: true,
                auth: RemoteAuthConfig::Bearer {
                    token: Some("${TEST_MYMESH_NOTES_TOKEN}".to_string()),
                    token_env: None,
                },
                headers: custom_headers,
                include_tools: vec![],
                exclude_tools: vec!["delete_all_notes".to_string()],
                read_only: false,
                request_timeout_secs: 10,
                catalog_ttl_secs: 300,
            },
            RemoteMcpConfig {
                id: "broken".to_string(),
                display_name: Some("Offline Sub-MCP".to_string()),
                url: format!("http://127.0.0.1:{dead_port}/mcp"),
                enabled: true,
                auth: RemoteAuthConfig::None,
                headers: BTreeMap::new(),
                include_tools: vec![],
                exclude_tools: vec![],
                read_only: false,
                request_timeout_secs: 2,
                catalog_ttl_secs: 300,
            },
        ],
    });

    let mesh_ct = CancellationToken::new();
    let mesh_app = build_http_router(mesh_config, mesh_ct.child_token()).unwrap();
    let mesh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mesh_addr = mesh_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mesh_listener, mesh_app).await.unwrap();
    });

    // 3. Connect downstream AI client to MyMesh
    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        StreamableHttpClientTransportConfig::with_uri(format!("http://{mesh_addr}/mcp"))
            .auth_header("gateway-master-token"),
    );
    let client = ().serve(transport).await.expect("connect to MyMesh");

    // 4. Verify Tools aggregation, prefixing, deduplication, exclude_tools, and fault isolation
    let tools = client.list_all_tools().await.expect("list_all_tools");
    let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(tool_names.contains(&"mymesh_status"));
    assert!(tool_names.contains(&"mymesh_refresh_remotes"));
    assert!(tool_names.contains(&"notes_search_notes"));
    assert!(
        tool_names.contains(&"notes_ping"),
        "expected smart deduplicated `notes_ping`, got: {tool_names:?}"
    );
    assert!(
        !tool_names.contains(&"notes_delete_all_notes"),
        "excluded tool should not be exposed"
    );

    // 5. Call proxied tool `notes_search_notes`
    let search_res = client
        .call_tool(
            CallToolRequestParams::new("notes_search_notes")
                .with_arguments(object!({ "query": "Cloud Run" })),
        )
        .await
        .expect("call notes_search_notes");
    assert_ne!(search_res.is_error, Some(true));
    let search_text = serde_json::to_string(&search_res.content).unwrap();
    assert!(search_text.contains("Rust MCP Federation works!"));

    // 6. Verify Prompts aggregation & forwarding (`notes_daily_digest`)
    let prompts = client.list_all_prompts().await.expect("list_all_prompts");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "notes_daily_digest");

    let mut prompt_req = GetPromptRequestParams::new("notes_daily_digest");
    prompt_req.arguments = Some(object!({ "topic": "MyMesh Architecture" }));
    let prompt_res = client
        .get_prompt(prompt_req)
        .await
        .expect("get_prompt notes_daily_digest");
    let prompt_json = serde_json::to_string(&prompt_res.messages).unwrap();
    assert!(prompt_json.contains("Summarize notes about: MyMesh Architecture"));

    // 7. Verify Resources & ResourceTemplates (`mymesh://notes/...` URI namespacing)
    let resources = client
        .list_all_resources()
        .await
        .expect("list_all_resources");
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0].uri, "mymesh://notes/note://2026/welcome.md");

    let templates = client
        .list_all_resource_templates()
        .await
        .expect("list_all_resource_templates");
    assert_eq!(templates.len(), 1);
    assert_eq!(
        templates[0].uri_template,
        "mymesh://notes/note://2026/{slug}.md"
    );

    // Read both listed resource and dynamically expanded template URI
    let read_res = client
        .read_resource(ReadResourceRequestParams::new(
            "mymesh://notes/note://2026/dynamic-roadmap.md",
        ))
        .await
        .expect("read_resource expanded template");
    let read_json = serde_json::to_string(&read_res.contents).unwrap();
    assert!(read_json.contains("Content of upstream resource `note://2026/dynamic-roadmap.md`"));
    assert!(read_json.contains("mymesh://notes/note://2026/dynamic-roadmap.md"));

    // 8. Verify dynamic upstream tool hot-reload via `mymesh_refresh_remotes`
    expose_extra_tool.store(true, Ordering::SeqCst);
    let refresh_res = client
        .call_tool(
            CallToolRequestParams::new("mymesh_refresh_remotes")
                .with_arguments(object!({ "remote_id": "notes" })),
        )
        .await
        .expect("call mymesh_refresh_remotes");
    assert_ne!(refresh_res.is_error, Some(true));

    let refreshed_tools = client.list_all_tools().await.unwrap();
    let refreshed_names: Vec<&str> = refreshed_tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(refreshed_names.contains(&"notes_export_markdown"));

    // 9. Verify `mymesh_status` reports both healthy `notes` and fault-isolated `broken`
    let status_res = client
        .call_tool(CallToolRequestParams::new("mymesh_status"))
        .await
        .unwrap();
    let status_text = serde_json::to_string(&status_res.content).unwrap();
    assert!(status_text.contains("Personal Notes"));
    assert!(status_text.contains("Offline Sub-MCP"));
    assert!(status_text.contains("last_error"));

    client.cancel().await.ok();
    mesh_ct.cancel();
    sub_ct.cancel();
}
