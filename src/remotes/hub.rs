use super::{
    client::{ManagedRemoteMcp, RemoteStatusReport},
    config::RemoteMcpConfig,
};
use futures::future::join_all;
use rmcp::{
    ErrorData as McpError,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetPromptRequestParams, GetPromptResponse, Prompt, ReadResourceRequestParams,
        ReadResourceResponse, Resource, ResourceContents, ResourceTemplate, Tool,
    },
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, RwLock},
};

pub const MYMESH_URI_SCHEME_PREFIX: &str = "mymesh://";

#[derive(Debug, Clone)]
struct RouteTarget {
    remote_id: String,
    upstream_name: String,
}

#[derive(Debug, Clone, Default)]
struct AggregatedCatalog {
    tools: Vec<Tool>,
    tool_by_name: HashMap<String, Tool>,
    tool_routes: HashMap<String, RouteTarget>,
    prompts: Vec<Prompt>,
    prompt_routes: HashMap<String, RouteTarget>,
    resources: Vec<Resource>,
    resource_templates: Vec<ResourceTemplate>,
    /// Unprefixed raw URI -> `remote_id` when unambiguous (fallback convenience)
    unique_raw_uri_routes: HashMap<String, Option<String>>,
}

/// Central federation registry aggregating Tools, Prompts, and Resources across
/// arbitrary Remote Sub-MCP servers.
pub struct RemoteMcpHub {
    nodes: BTreeMap<String, Arc<ManagedRemoteMcp>>,
    catalog: RwLock<AggregatedCatalog>,
}

impl RemoteMcpHub {
    pub fn new(configs: Vec<RemoteMcpConfig>) -> Result<Self, String> {
        let mut nodes = BTreeMap::new();
        for cfg in configs {
            let id = cfg.id.clone();
            let node = Arc::new(ManagedRemoteMcp::new(cfg)?);
            nodes.insert(id, node);
        }
        Ok(Self {
            nodes,
            catalog: RwLock::new(AggregatedCatalog::default()),
        })
    }

    pub fn has_enabled_remotes(&self) -> bool {
        self.nodes.values().any(|n| n.config().enabled)
    }

    /// Non-blocking warm-up helper that can be spawned in the background on server boot.
    pub fn spawn_background_warmup(self: &Arc<Self>, reserved_local_tools: HashSet<String>) {
        if !self.has_enabled_remotes() {
            return;
        }
        let hub = self.clone();
        tokio::spawn(async move {
            let _ = hub.refresh_if_needed(&reserved_local_tools).await;
        });
    }

    /// Refreshes any stale/dirty remote nodes concurrently and rebuilds the aggregated catalog.
    pub async fn refresh_if_needed(&self, reserved_local_tools: &HashSet<String>) {
        let stale_nodes: Vec<Arc<ManagedRemoteMcp>> = self
            .nodes
            .values()
            .filter(|n| n.needs_refresh())
            .cloned()
            .collect();

        if stale_nodes.is_empty() {
            return;
        }

        join_all(stale_nodes.iter().map(|node| node.refresh_catalog(false))).await;
        self.rebuild_snapshot(reserved_local_tools);
    }

    /// Forces an immediate catalog refresh on one specific `remote_id` or all enabled remotes.
    pub async fn force_refresh(
        &self,
        target_id: Option<&str>,
        reserved_local_tools: &HashSet<String>,
    ) -> Result<Vec<RemoteStatusReport>, String> {
        if let Some(id) = target_id.map(str::trim).filter(|s| !s.is_empty()) {
            let normalized = id.to_ascii_lowercase().replace('-', "_");
            let node = self
                .nodes
                .get(&normalized)
                .ok_or_else(|| format!("Unknown remote MCP id `{id}`"))?;
            let _ = node.refresh_catalog(true).await;
        } else {
            let enabled_nodes: Vec<Arc<ManagedRemoteMcp>> = self
                .nodes
                .values()
                .filter(|n| n.config().enabled)
                .cloned()
                .collect();
            join_all(enabled_nodes.iter().map(|node| node.refresh_catalog(true))).await;
        }

        self.rebuild_snapshot(reserved_local_tools);
        Ok(self.status_reports().await)
    }

    pub async fn status_reports(&self) -> Vec<RemoteStatusReport> {
        join_all(self.nodes.values().map(|n| n.status_report())).await
    }

    /// Synchronous lookup used by `ServerHandler::get_tool(&self, name)` for SEP-2243 validation.
    pub fn get_cached_tool(&self, exposed_name: &str) -> Option<Tool> {
        let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        guard.tool_by_name.get(exposed_name).cloned()
    }

    pub async fn list_tools(&self, reserved_local_tools: &HashSet<String>) -> Vec<Tool> {
        self.refresh_if_needed(reserved_local_tools).await;
        let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        guard.tools.clone()
    }

    pub async fn list_prompts(&self, reserved_local_tools: &HashSet<String>) -> Vec<Prompt> {
        self.refresh_if_needed(reserved_local_tools).await;
        let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        guard.prompts.clone()
    }

    pub async fn list_resources(&self, reserved_local_tools: &HashSet<String>) -> Vec<Resource> {
        self.refresh_if_needed(reserved_local_tools).await;
        let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        guard.resources.clone()
    }

    pub async fn list_resource_templates(
        &self,
        reserved_local_tools: &HashSet<String>,
    ) -> Vec<ResourceTemplate> {
        self.refresh_if_needed(reserved_local_tools).await;
        let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        guard.resource_templates.clone()
    }

    pub async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        reserved_local_tools: &HashSet<String>,
    ) -> Result<CallToolResponse, McpError> {
        let mut target = {
            let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            guard.tool_routes.get(request.name.as_ref()).cloned()
        };

        if target.is_none() {
            self.refresh_if_needed(reserved_local_tools).await;
            let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            target = guard.tool_routes.get(request.name.as_ref()).cloned();
        }

        let Some(route) = target else {
            return Err(McpError::invalid_params(
                format!("tool `{}` not found", request.name),
                None,
            ));
        };

        let Some(node) = self.nodes.get(&route.remote_id).cloned() else {
            return Err(McpError::internal_error(
                format!("remote MCP `{}` not registered", route.remote_id),
                None,
            ));
        };

        request.name = Cow::Owned(route.upstream_name);
        match node.call_tool(request).await {
            Ok(resp) => Ok(resp),
            // Surface downstream transport/timeout failures as visible tool error content
            // rather than opaque JSON-RPC internal errors, per MCP best practices.
            Err(err_msg) => Ok(CallToolResult::error(vec![ContentBlock::text(err_msg)]).into()),
        }
    }

    pub async fn get_prompt(
        &self,
        mut request: GetPromptRequestParams,
        reserved_local_tools: &HashSet<String>,
    ) -> Result<GetPromptResponse, McpError> {
        let mut target = {
            let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            guard.prompt_routes.get(&request.name).cloned()
        };

        if target.is_none() {
            self.refresh_if_needed(reserved_local_tools).await;
            let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            target = guard.prompt_routes.get(&request.name).cloned();
        }

        let Some(route) = target else {
            return Err(McpError::invalid_params(
                format!("prompt `{}` not found", request.name),
                None,
            ));
        };

        let Some(node) = self.nodes.get(&route.remote_id).cloned() else {
            return Err(McpError::internal_error(
                format!("remote MCP `{}` not registered", route.remote_id),
                None,
            ));
        };

        request.name = route.upstream_name;
        node.get_prompt(request)
            .await
            .map_err(|e| McpError::internal_error(e, None))
    }

    pub async fn read_resource(
        &self,
        mut request: ReadResourceRequestParams,
        reserved_local_tools: &HashSet<String>,
    ) -> Result<ReadResourceResponse, McpError> {
        let incoming_uri = request.uri.clone();
        let resolved = if let Some((remote_id, raw_uri)) = unwrap_remote_uri(&incoming_uri) {
            Some((remote_id.to_string(), raw_uri.to_string(), true))
        } else {
            self.refresh_if_needed(reserved_local_tools).await;
            let guard = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            guard
                .unique_raw_uri_routes
                .get(&incoming_uri)
                .and_then(|opt| opt.clone())
                .map(|remote_id| (remote_id, incoming_uri.clone(), false))
        };

        let Some((remote_id, upstream_uri, was_wrapped)) = resolved else {
            return Err(McpError::resource_not_found(
                format!("resource `{incoming_uri}` not found"),
                None,
            ));
        };

        let Some(node) = self.nodes.get(&remote_id).cloned() else {
            return Err(McpError::resource_not_found(
                format!("unknown remote MCP `{remote_id}` in URI `{incoming_uri}`"),
                None,
            ));
        };

        request.uri = upstream_uri;
        let mut resp = node
            .read_resource(request)
            .await
            .map_err(|e| McpError::internal_error(e, None))?;

        if was_wrapped
            && let ReadResourceResponse::Complete(ref mut result) = resp
        {
            for item in &mut result.contents {
                match item {
                    ResourceContents::TextResourceContents { uri, .. }
                    | ResourceContents::BlobResourceContents { uri, .. } => {
                        *uri = wrap_remote_uri(&remote_id, uri);
                    }
                    _ => {}
                }
            }
        }

        Ok(resp)
    }

    fn rebuild_snapshot(&self, reserved_local_tools: &HashSet<String>) {
        let mut next = AggregatedCatalog::default();

        for (remote_id, node) in &self.nodes {
            if !node.config().enabled {
                continue;
            }
            let label = node.config().display_label();
            let raw = node.cached_catalog();

            // 1. Namespace Tools (`<id>_<name>`)
            for mut tool in raw.tools {
                let upstream_name = tool.name.to_string();
                let exposed_name = namespace_identifier(remote_id, &upstream_name);

                if reserved_local_tools.contains(&exposed_name)
                    || next.tool_routes.contains_key(&exposed_name)
                {
                    tracing::warn!(
                        remote = %remote_id,
                        exposed_name = %exposed_name,
                        "Skipping remote tool due to name collision with an existing tool"
                    );
                    continue;
                }

                tool.name = Cow::Owned(exposed_name.clone());
                let desc = match tool.description.take() {
                    Some(d) if !d.trim().is_empty() => format!("[{label}] {d}"),
                    _ => format!("[{label}] Remote tool `{upstream_name}`"),
                };
                tool.description = Some(Cow::Owned(desc));

                next.tool_by_name.insert(exposed_name.clone(), tool.clone());
                next.tool_routes.insert(
                    exposed_name,
                    RouteTarget {
                        remote_id: remote_id.clone(),
                        upstream_name,
                    },
                );
                next.tools.push(tool);
            }

            // 2. Namespace Prompts (`<id>_<name>`)
            for mut prompt in raw.prompts {
                let upstream_name = prompt.name.clone();
                let exposed_name = namespace_identifier(remote_id, &upstream_name);
                if next.prompt_routes.contains_key(&exposed_name) {
                    continue;
                }

                prompt.name = exposed_name.clone();
                let desc = match prompt.description.take() {
                    Some(d) if !d.trim().is_empty() => format!("[{label}] {d}"),
                    _ => format!("[{label}] Remote prompt `{upstream_name}`"),
                };
                prompt.description = Some(desc);

                next.prompt_routes.insert(
                    exposed_name,
                    RouteTarget {
                        remote_id: remote_id.clone(),
                        upstream_name,
                    },
                );
                next.prompts.push(prompt);
            }

            // 3. Namespace Resources (`mymesh://<id>/<raw_uri>`)
            for mut resource in raw.resources {
                let raw_uri = resource.uri.clone();
                next.unique_raw_uri_routes
                    .entry(raw_uri.clone())
                    .and_modify(|entry| *entry = None) // Ambiguous across multiple remotes
                    .or_insert_with(|| Some(remote_id.clone()));

                resource.uri = wrap_remote_uri(remote_id, &raw_uri);
                let desc = match resource.description.take() {
                    Some(d) if !d.trim().is_empty() => format!("[{label}] {d}"),
                    _ => format!("[{label}] {raw_uri}"),
                };
                resource.description = Some(desc);
                next.resources.push(resource);
            }

            // 4. Namespace Resource Templates (`mymesh://<id>/<raw_uri_template>`)
            for mut tpl in raw.resource_templates {
                let raw_tpl = tpl.uri_template.clone();
                tpl.uri_template = wrap_remote_uri(remote_id, &raw_tpl);
                let desc = match tpl.description.take() {
                    Some(d) if !d.trim().is_empty() => format!("[{label}] {d}"),
                    _ => format!("[{label}] {raw_tpl}"),
                };
                tpl.description = Some(desc);
                next.resource_templates.push(tpl);
            }
        }

        next.tools.sort_by(|a, b| a.name.cmp(&b.name));
        next.prompts.sort_by(|a, b| a.name.cmp(&b.name));

        let mut guard = self.catalog.write().unwrap_or_else(|e| e.into_inner());
        *guard = next;
    }
}

/// Prefixes `name` with `<remote_id>_` unless `name` already begins with `<remote_id>_`.
pub fn namespace_identifier(remote_id: &str, upstream_name: &str) -> String {
    let prefix = format!("{remote_id}_");
    if upstream_name.starts_with(&prefix) {
        upstream_name.to_string()
    } else {
        format!("{prefix}{upstream_name}")
    }
}

/// Wraps an upstream resource URI or RFC 6570 URI template into `mymesh://<remote_id>/<raw_uri>`.
pub fn wrap_remote_uri(remote_id: &str, raw_uri: &str) -> String {
    format!("{MYMESH_URI_SCHEME_PREFIX}{remote_id}/{raw_uri}")
}

/// Extracts `(remote_id, raw_uri)` from a `mymesh://<remote_id>/<raw_uri>` URI.
pub fn unwrap_remote_uri(uri: &str) -> Option<(&str, &str)> {
    let rest = uri.strip_prefix(MYMESH_URI_SCHEME_PREFIX)?;
    let (remote_id, raw_uri) = rest.split_once('/')?;
    if remote_id.is_empty() || raw_uri.is_empty() {
        return None;
    }
    Some((remote_id, raw_uri))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_namespace_identifier_and_uri_roundtrip() {
        assert_eq!(
            namespace_identifier("github", "create_issue"),
            "github_create_issue"
        );
        assert_eq!(
            namespace_identifier("github", "github_search"),
            "github_search"
        );

        let wrapped = wrap_remote_uri("notes", "note://2026/summary.md");
        assert_eq!(wrapped, "mymesh://notes/note://2026/summary.md");
        assert_eq!(
            unwrap_remote_uri(&wrapped),
            Some(("notes", "note://2026/summary.md"))
        );
    }
}
