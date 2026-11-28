use super::{
    auth::{DynamicAuthHttpClient, UpstreamAuthResolver},
    config::RemoteMcpConfig,
};
use chrono::{DateTime, Utc};
use rmcp::{
    ClientHandler, Peer, RoleClient, ServiceError, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig,
        GetPromptRequestParams, GetPromptResponse, Implementation, Prompt,
        ReadResourceRequestParams, ReadResourceResponse, Resource, ResourceTemplate, Tool,
    },
    service::{NotificationContext, RunningService},
    transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    },
};
use serde::Serialize;
use std::{
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const MAX_LIST_PAGES: usize = 32;

/// Raw catalog items discovered from a single upstream Remote MCP server
/// (before MyMesh prefixing / URI namespacing).
#[derive(Debug, Clone, Default)]
pub struct UpstreamCatalog {
    pub tools: Vec<Tool>,
    pub prompts: Vec<Prompt>,
    pub resources: Vec<Resource>,
    pub resource_templates: Vec<ResourceTemplate>,
}

#[derive(Debug, Clone)]
struct CachedNodeState {
    catalog: UpstreamCatalog,
    fetched_at: Option<Instant>,
    fetched_at_utc: Option<DateTime<Utc>>,
    last_latency_ms: Option<u64>,
    last_error: Option<String>,
}

impl Default for CachedNodeState {
    fn default() -> Self {
        Self {
            catalog: UpstreamCatalog::default(),
            fetched_at: None,
            fetched_at_utc: None,
            last_latency_ms: None,
            last_error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteStatusReport {
    pub id: String,
    pub display_name: String,
    pub url: String,
    pub enabled: bool,
    pub auth_mode: &'static str,
    pub connected: bool,
    pub tools_count: usize,
    pub prompts_count: usize,
    pub resources_count: usize,
    pub resource_templates_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_refresh_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// ClientHandler attached to each upstream connection so `list_changed` notifications
/// immediately mark this node's cached catalog as dirty.
#[derive(Clone)]
pub struct RemoteClientHandler {
    remote_id: String,
    dirty_flag: Arc<AtomicBool>,
}

impl ClientHandler for RemoteClientHandler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("mymesh-mcp-gateway", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        tracing::info!(remote = %self.remote_id, "Upstream notified tools/list_changed; marking cache dirty");
        self.dirty_flag.store(true, Ordering::Release);
    }

    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        tracing::info!(remote = %self.remote_id, "Upstream notified prompts/list_changed; marking cache dirty");
        self.dirty_flag.store(true, Ordering::Release);
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        tracing::info!(remote = %self.remote_id, "Upstream notified resources/list_changed; marking cache dirty");
        self.dirty_flag.store(true, Ordering::Release);
    }
}

/// Manages the fault-isolated connection, TTL catalog cache, and RPC forwarding
/// for a single mounted Remote Sub-MCP server.
pub struct ManagedRemoteMcp {
    config: RemoteMcpConfig,
    http_client: DynamicAuthHttpClient,
    connection: Mutex<Option<RunningService<RoleClient, RemoteClientHandler>>>,
    refresh_lock: Mutex<()>,
    state: RwLock<CachedNodeState>,
    dirty: Arc<AtomicBool>,
}

impl ManagedRemoteMcp {
    pub fn new(config: RemoteMcpConfig) -> Result<Self, String> {
        let timeout = Duration::from_secs(config.request_timeout_secs);
        let is_loopback = url::Url::parse(&config.url).ok().is_some_and(|u| {
            matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
        });
        let mut builder = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("mymesh-mcp/", env!("CARGO_PKG_VERSION")));
        if is_loopback {
            builder = builder.no_proxy();
        }
        let raw_http = builder
            .build()
            .map_err(|e| format!("Failed to create HTTP client for remote `{}`: {e}", config.id))?;

        let resolver = Arc::new(UpstreamAuthResolver::new(&config)?);
        let http_client = DynamicAuthHttpClient::new(raw_http, resolver);

        Ok(Self {
            config,
            http_client,
            connection: Mutex::new(None),
            refresh_lock: Mutex::new(()),
            state: RwLock::new(CachedNodeState::default()),
            dirty: Arc::new(AtomicBool::new(true)),
        })
    }

    pub fn config(&self) -> &RemoteMcpConfig {
        &self.config
    }

    pub fn needs_refresh(&self) -> bool {
        if !self.config.enabled {
            return false;
        }
        if self.dirty.load(Ordering::Acquire) {
            return true;
        }
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        match guard.fetched_at {
            None => true,
            Some(ts) => ts.elapsed() >= Duration::from_secs(self.config.catalog_ttl_secs),
        }
    }

    pub fn cached_catalog(&self) -> UpstreamCatalog {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard.catalog.clone()
    }

    pub async fn status_report(&self) -> RemoteStatusReport {
        let connected = if self.config.enabled {
            self.connection.lock().await.is_some()
        } else {
            false
        };
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        RemoteStatusReport {
            id: self.config.id.clone(),
            display_name: self.config.display_label().to_string(),
            url: self.config.url.clone(),
            enabled: self.config.enabled,
            auth_mode: self.config.auth_mode_name(),
            connected,
            tools_count: guard.catalog.tools.len(),
            prompts_count: guard.catalog.prompts.len(),
            resources_count: guard.catalog.resources.len(),
            resource_templates_count: guard.catalog.resource_templates.len(),
            last_refresh_utc: guard.fetched_at_utc.map(|dt| dt.to_rfc3339()),
            last_latency_ms: guard.last_latency_ms,
            last_error: guard.last_error.clone(),
        }
    }

    async fn connect_fresh_peer(&self) -> Result<Peer<RoleClient>, String> {
        let transport_cfg = StreamableHttpClientTransportConfig::with_uri(self.config.url.clone())
            .reinit_on_expired_session(true);
        let transport =
            StreamableHttpClientTransport::with_client(self.http_client.clone(), transport_cfg);

        let handler = RemoteClientHandler {
            remote_id: self.config.id.clone(),
            dirty_flag: self.dirty.clone(),
        };

        let timeout = Duration::from_secs(self.config.request_timeout_secs);
        let running = tokio::time::timeout(timeout, handler.serve(transport))
            .await
            .map_err(|_| {
                format!(
                    "Timed out after {}s initializing remote MCP `{}` ({})",
                    self.config.request_timeout_secs, self.config.id, self.config.url
                )
            })?
            .map_err(|e| {
                format!(
                    "Failed to initialize remote MCP `{}` ({}): {e}",
                    self.config.id, self.config.url
                )
            })?;

        let peer = running.peer().clone();
        let mut guard = self.connection.lock().await;
        if let Some(old) = guard.replace(running) {
            tokio::spawn(async move {
                let _ = old.cancel().await;
            });
        }
        Ok(peer)
    }

    async fn get_or_connect_peer(&self, force_reconnect: bool) -> Result<Peer<RoleClient>, String> {
        if !force_reconnect {
            let guard = self.connection.lock().await;
            if let Some(running) = guard.as_ref() {
                return Ok(running.peer().clone());
            }
        }
        self.connect_fresh_peer().await
    }

    async fn invalidate_connection(&self) {
        let mut guard = self.connection.lock().await;
        if let Some(old) = guard.take() {
            tokio::spawn(async move {
                let _ = old.cancel().await;
            });
        }
    }

    /// Refreshes this upstream server's catalog if needed (or unconditionally when `force = true`).
    pub async fn refresh_catalog(&self, force: bool) -> Result<UpstreamCatalog, String> {
        if !self.config.enabled {
            return Ok(UpstreamCatalog::default());
        }
        if !force && !self.needs_refresh() {
            return Ok(self.cached_catalog());
        }

        let _refresh_guard = self.refresh_lock.lock().await;
        if !force && !self.needs_refresh() {
            return Ok(self.cached_catalog());
        }

        let started = Instant::now();
        let outcome = self.fetch_catalog_inner(force).await;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let mut state_guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        state_guard.last_latency_ms = Some(elapsed_ms);

        match outcome {
            Ok(catalog) => {
                state_guard.catalog = catalog.clone();
                state_guard.fetched_at = Some(Instant::now());
                state_guard.fetched_at_utc = Some(Utc::now());
                state_guard.last_error = None;
                self.dirty.store(false, Ordering::Release);
                Ok(catalog)
            }
            Err(err) => {
                tracing::warn!(
                    remote = %self.config.id,
                    url = %self.config.url,
                    error = %err,
                    "Failed to refresh remote MCP catalog"
                );
                state_guard.last_error = Some(err.clone());
                // Avoid hammering a broken upstream on every single tools/list call:
                // back off for min(catalog_ttl_secs, 15s) unless explicitly forced via mymesh_refresh_remotes.
                let backoff_secs = self.config.catalog_ttl_secs.min(15);
                let synthetic_age = Duration::from_secs(
                    self.config.catalog_ttl_secs.saturating_sub(backoff_secs),
                );
                state_guard.fetched_at = Instant::now().checked_sub(synthetic_age);
                self.dirty.store(false, Ordering::Release);
                Err(err)
            }
        }
    }

    async fn fetch_catalog_inner(&self, force_reconnect: bool) -> Result<UpstreamCatalog, String> {
        let mut peer = self.get_or_connect_peer(force_reconnect).await?;
        match self.query_peer_catalog(&peer).await {
            Ok(cat) => Ok(cat),
            Err(err) if is_recoverable_transport_error(&err) && !force_reconnect => {
                tracing::info!(
                    remote = %self.config.id,
                    "Reconnecting remote MCP after transport error during catalog discovery"
                );
                peer = self.get_or_connect_peer(true).await?;
                self.query_peer_catalog(&peer)
                    .await
                    .map_err(|e| format!("Catalog discovery failed for `{}`: {e}", self.config.id))
            }
            Err(err) => Err(format!(
                "Catalog discovery failed for `{}`: {err}",
                self.config.id
            )),
        }
    }

    async fn query_peer_catalog(
        &self,
        peer: &Peer<RoleClient>,
    ) -> Result<UpstreamCatalog, ServiceError> {
        let timeout = Duration::from_secs(self.config.request_timeout_secs);
        let peer_caps = peer.peer_info().map(|info| info.capabilities.clone());

        let supports_tools = peer_caps
            .as_ref()
            .is_none_or(|caps| caps.tools.is_some());
        let supports_prompts = peer_caps
            .as_ref()
            .is_some_and(|caps| caps.prompts.is_some());
        let supports_resources = peer_caps
            .as_ref()
            .is_some_and(|caps| caps.resources.is_some());

        let tools = if supports_tools {
            let merged = tokio::time::timeout(
                timeout,
                peer.list_all_tools_with_max_pages(MAX_LIST_PAGES),
            )
            .await
            .map_err(|_| ServiceError::Timeout { timeout })??;

            merged
                .items
                .into_iter()
                .filter(|t| {
                    let ro = t.annotations.as_ref().and_then(|a| a.read_only_hint);
                    self.config.allows_tool(t.name.as_ref(), ro)
                })
                .collect()
        } else {
            vec![]
        };

        let prompts = if supports_prompts {
            match tokio::time::timeout(
                timeout,
                peer.list_all_prompts_with_max_pages(MAX_LIST_PAGES),
            )
            .await
            {
                Ok(Ok(merged)) => merged.items,
                Ok(Err(ServiceError::McpError(e)))
                    if e.code == rmcp::model::ErrorCode::METHOD_NOT_FOUND =>
                {
                    vec![]
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(ServiceError::Timeout { timeout }),
            }
        } else {
            vec![]
        };

        let (resources, resource_templates) = if supports_resources {
            let res_list = match tokio::time::timeout(
                timeout,
                peer.list_all_resources_with_max_pages(MAX_LIST_PAGES),
            )
            .await
            {
                Ok(Ok(merged)) => merged.items,
                Ok(Err(ServiceError::McpError(e)))
                    if e.code == rmcp::model::ErrorCode::METHOD_NOT_FOUND =>
                {
                    vec![]
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(ServiceError::Timeout { timeout }),
            };

            let tpl_list = match tokio::time::timeout(
                timeout,
                peer.list_all_resource_templates_with_max_pages(MAX_LIST_PAGES),
            )
            .await
            {
                Ok(Ok(merged)) => merged.items,
                // Many servers implement `resources/list` without `resources/templates/list`
                Ok(Err(ServiceError::McpError(_))) => vec![],
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(ServiceError::Timeout { timeout }),
            };

            (res_list, tpl_list)
        } else {
            (vec![], vec![])
        };

        Ok(UpstreamCatalog {
            tools,
            prompts,
            resources,
            resource_templates,
        })
    }

    pub async fn call_tool(
        &self,
        params: CallToolRequestParams,
    ) -> Result<CallToolResponse, String> {
        let timeout = Duration::from_secs(self.config.request_timeout_secs);
        let peer = self.get_or_connect_peer(false).await?;

        match tokio::time::timeout(timeout, peer.call_tool_once(params.clone())).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(err)) if is_recoverable_transport_error(&err) => {
                self.invalidate_connection().await;
                let fresh_peer = self.get_or_connect_peer(true).await?;
                tokio::time::timeout(timeout, fresh_peer.call_tool_once(params))
                    .await
                    .map_err(|_| {
                        format!(
                            "Remote MCP `{}` tool call timed out after {}s",
                            self.config.id, self.config.request_timeout_secs
                        )
                    })?
                    .map_err(|e| format!("Remote MCP `{}` tool call error: {e}", self.config.id))
            }
            Ok(Err(err)) => Err(format!(
                "Remote MCP `{}` tool call error: {err}",
                self.config.id
            )),
            Err(_) => Err(format!(
                "Remote MCP `{}` tool call timed out after {}s",
                self.config.id, self.config.request_timeout_secs
            )),
        }
    }

    pub async fn get_prompt(
        &self,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResponse, String> {
        let timeout = Duration::from_secs(self.config.request_timeout_secs);
        let peer = self.get_or_connect_peer(false).await?;

        match tokio::time::timeout(timeout, peer.get_prompt_once(params.clone())).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(err)) if is_recoverable_transport_error(&err) => {
                self.invalidate_connection().await;
                let fresh_peer = self.get_or_connect_peer(true).await?;
                tokio::time::timeout(timeout, fresh_peer.get_prompt_once(params))
                    .await
                    .map_err(|_| {
                        format!(
                            "Remote MCP `{}` get_prompt timed out after {}s",
                            self.config.id, self.config.request_timeout_secs
                        )
                    })?
                    .map_err(|e| format!("Remote MCP `{}` get_prompt error: {e}", self.config.id))
            }
            Ok(Err(err)) => Err(format!(
                "Remote MCP `{}` get_prompt error: {err}",
                self.config.id
            )),
            Err(_) => Err(format!(
                "Remote MCP `{}` get_prompt timed out after {}s",
                self.config.id, self.config.request_timeout_secs
            )),
        }
    }

    pub async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResponse, String> {
        let timeout = Duration::from_secs(self.config.request_timeout_secs);
        let peer = self.get_or_connect_peer(false).await?;

        match tokio::time::timeout(timeout, peer.read_resource_once(params.clone())).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(err)) if is_recoverable_transport_error(&err) => {
                self.invalidate_connection().await;
                let fresh_peer = self.get_or_connect_peer(true).await?;
                tokio::time::timeout(timeout, fresh_peer.read_resource_once(params))
                    .await
                    .map_err(|_| {
                        format!(
                            "Remote MCP `{}` read_resource timed out after {}s",
                            self.config.id, self.config.request_timeout_secs
                        )
                    })?
                    .map_err(|e| {
                        format!("Remote MCP `{}` read_resource error: {e}", self.config.id)
                    })
            }
            Ok(Err(err)) => Err(format!(
                "Remote MCP `{}` read_resource error: {err}",
                self.config.id
            )),
            Err(_) => Err(format!(
                "Remote MCP `{}` read_resource timed out after {}s",
                self.config.id, self.config.request_timeout_secs
            )),
        }
    }
}

fn is_recoverable_transport_error(err: &ServiceError) -> bool {
    matches!(
        err,
        ServiceError::TransportClosed | ServiceError::TransportSend(_)
    )
}
