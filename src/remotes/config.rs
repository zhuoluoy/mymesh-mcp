use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    env,
};
use url::Url;

pub const DEFAULT_REMOTE_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_REMOTE_CATALOG_TTL_SECS: u64 = 300;
const RESERVED_PREFIXES: &[&str] = &["mymesh", "icloud", "bark"];

fn default_true() -> bool {
    true
}

fn default_timeout_secs() -> u64 {
    DEFAULT_REMOTE_TIMEOUT_SECS
}

fn default_catalog_ttl_secs() -> u64 {
    DEFAULT_REMOTE_CATALOG_TTL_SECS
}

/// Declarative configuration for mounting an arbitrary Remote MCP server as a Sub-MCP
/// inside MyMesh.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RemoteMcpConfig {
    /// Short unique identifier used for `<id>_<tool>` / `<id>_<prompt>` prefixing
    /// and `mymesh://<id>/<uri>` resource routing (normalized `-` -> `_`, lowercase).
    pub id: String,

    /// Optional human-readable name shown in descriptions and `mymesh_status`.
    #[serde(default)]
    pub display_name: Option<String>,

    /// Streamable HTTP endpoint URL of the upstream Remote MCP server.
    pub url: String,

    /// Whether this remote server is active (defaults to `true`).
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Upstream authentication mode.
    #[serde(default)]
    pub auth: RemoteAuthConfig,

    /// Additional HTTP headers sent on every request to this remote MCP server.
    /// Values support `${ENV_VAR}` interpolation.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,

    /// Optional allowlist of upstream tool names (before `<id>_` prefixing).
    /// Empty means allow all tools (subject to `exclude_tools` and `read_only`).
    #[serde(default)]
    pub include_tools: Vec<String>,

    /// Optional denylist of upstream tool names (before `<id>_` prefixing).
    #[serde(default)]
    pub exclude_tools: Vec<String>,

    /// When `true`, only exposes upstream tools annotated with `readOnlyHint = true`.
    #[serde(default)]
    pub read_only: bool,

    /// Per-request timeout in seconds (defaults to 30s).
    #[serde(default = "default_timeout_secs")]
    pub request_timeout_secs: u64,

    /// In-memory catalog cache TTL in seconds (defaults to 300s).
    #[serde(default = "default_catalog_ttl_secs")]
    pub catalog_ttl_secs: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteAuthConfig {
    #[default]
    None,

    /// Static or `${ENV_VAR}`-interpolated Bearer token (or read directly via `token_env`).
    Bearer {
        #[serde(default)]
        token: Option<String>,
        #[serde(default)]
        token_env: Option<String>,
    },

    /// Mints short-lived OIDC Identity Tokens from the Google Cloud Run Metadata Server
    /// (`.../instance/service-accounts/default/identity?audience=...&format=full`),
    /// ideal for calling private `--no-allow-unauthenticated` Cloud Run Sub-MCPs.
    GoogleIdToken {
        /// Target OIDC audience; defaults to the origin (`scheme://host[:port]`) of `url`.
        #[serde(default)]
        audience: Option<String>,
        /// Optional override for local unit testing of the GCP Metadata Server base URL.
        #[serde(default, skip_serializing)]
        metadata_base_url: Option<String>,
    },

    /// Mints OAuth2 Access Tokens from the Google Cloud Run Metadata Server
    /// (`.../instance/service-accounts/default/token`), ideal for Google official remote MCPs.
    GoogleAccessToken {
        /// Optional billing/quota project injected as `X-Goog-User-Project`.
        #[serde(default)]
        quota_project: Option<String>,
        /// Optional override for local unit testing of the GCP Metadata Server base URL.
        #[serde(default, skip_serializing)]
        metadata_base_url: Option<String>,
    },
}

impl RemoteMcpConfig {
    pub fn display_label(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.id)
    }

    pub fn auth_mode_name(&self) -> &'static str {
        match &self.auth {
            RemoteAuthConfig::None => "none",
            RemoteAuthConfig::Bearer { .. } => "bearer",
            RemoteAuthConfig::GoogleIdToken { .. } => "google_id_token",
            RemoteAuthConfig::GoogleAccessToken { .. } => "google_access_token",
        }
    }

    /// Normalizes `id` (`-` -> `_`, lowercase) and validates URL, reserved prefixes, and timeouts.
    pub fn normalize_and_validate(&mut self) -> Result<(), String> {
        let normalized = self.id.trim().to_ascii_lowercase().replace('-', "_");
        if normalized.is_empty() {
            return Err("Remote MCP `id` must not be empty".to_string());
        }
        if !normalized
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            || normalized.starts_with('_')
            || normalized.ends_with('_')
        {
            return Err(format!(
                "Invalid remote MCP id `{}`: only `[a-z0-9_-]` are allowed and cannot start/end with `_`",
                self.id
            ));
        }
        if RESERVED_PREFIXES.contains(&normalized.as_str()) {
            return Err(format!(
                "Remote MCP id `{normalized}` is reserved by MyMesh native modules"
            ));
        }
        self.id = normalized;

        let parsed_url = Url::parse(self.url.trim())
            .map_err(|e| format!("Invalid URL `{}` for remote `{}`: {e}", self.url, self.id))?;
        if !matches!(parsed_url.scheme(), "http" | "https") {
            return Err(format!(
                "Unsupported URL scheme `{}` for remote `{}` (expected http or https)",
                parsed_url.scheme(),
                self.id
            ));
        }
        self.url = parsed_url.to_string();

        if self.request_timeout_secs == 0 {
            self.request_timeout_secs = DEFAULT_REMOTE_TIMEOUT_SECS;
        }
        if self.catalog_ttl_secs == 0 {
            self.catalog_ttl_secs = DEFAULT_REMOTE_CATALOG_TTL_SECS;
        }

        Ok(())
    }

    pub fn allows_tool(&self, upstream_name: &str, is_read_only_hint: Option<bool>) -> bool {
        if self.read_only && is_read_only_hint != Some(true) {
            return false;
        }
        if !self.include_tools.is_empty()
            && !self.include_tools.iter().any(|t| t == upstream_name)
        {
            return false;
        }
        if self.exclude_tools.iter().any(|t| t == upstream_name) {
            return false;
        }
        true
    }
}

pub fn normalize_and_validate_remotes(
    mut remotes: Vec<RemoteMcpConfig>,
) -> Result<Vec<RemoteMcpConfig>, String> {
    let mut seen = HashSet::with_capacity(remotes.len());
    for remote in &mut remotes {
        remote.normalize_and_validate()?;
        if !seen.insert(remote.id.clone()) {
            return Err(format!("Duplicate remote MCP id `{}`", remote.id));
        }
    }
    Ok(remotes)
}

/// Expands `${VAR_NAME}` placeholders in a string using `get_env`.
/// Returns an error if a referenced environment variable is missing or empty.
pub fn expand_env_placeholders_with<F>(input: &str, get_env: F) -> Result<String, String>
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find('}') else {
            return Err(format!("Unclosed `${{...}}` placeholder in `{input}`"));
        };
        let var_name = after_start[..end].trim();
        if var_name.is_empty() {
            return Err("Empty `${}` environment variable placeholder".to_string());
        }
        let val = get_env(var_name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                format!("Environment variable `{var_name}` referenced via `${{{var_name}}}` is not set")
            })?;
        out.push_str(&val);
        rest = &after_start[end + 1..];
    }

    out.push_str(rest);
    Ok(out)
}

pub fn expand_env_placeholders(input: &str) -> Result<String, String> {
    expand_env_placeholders_with(input, |k| env::var(k).ok())
}

/// Computes the Default OIDC audience (`scheme://host[:port]`) for a target Cloud Run URL.
pub fn default_origin_audience(raw_url: &str) -> Result<String, String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("Invalid URL `{raw_url}`: {e}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("URL `{raw_url}` has no host"))?;
    match parsed.port() {
        Some(port) => Ok(format!("{}://{host}:{port}", parsed.scheme())),
        None => Ok(format!("{}://{host}", parsed.scheme())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_expand_env_placeholders() {
        let mut vars = HashMap::new();
        vars.insert("SECRET_TOKEN".to_string(), "tok_123".to_string());
        vars.insert("PROJECT_ID".to_string(), "lychee-martini".to_string());

        let rendered = expand_env_placeholders_with(
            "Bearer ${SECRET_TOKEN}@${PROJECT_ID}",
            |k| vars.get(k).cloned(),
        )
        .unwrap();
        assert_eq!(rendered, "Bearer tok_123@lychee-martini");

        let missing = expand_env_placeholders_with("${NO_SUCH_VAR}", |k| vars.get(k).cloned());
        assert!(missing.is_err());
    }

    #[test]
    fn test_validate_remote_ids_and_tool_filters() {
        let remotes = vec![RemoteMcpConfig {
            id: "GitHub-Copilot".to_string(),
            display_name: None,
            url: "https://api.githubcopilot.com/mcp".to_string(),
            enabled: true,
            auth: RemoteAuthConfig::None,
            headers: BTreeMap::new(),
            include_tools: vec!["search_issues".to_string(), "delete_repo".to_string()],
            exclude_tools: vec!["delete_repo".to_string()],
            read_only: true,
            request_timeout_secs: 0,
            catalog_ttl_secs: 0,
        }];

        let validated = normalize_and_validate_remotes(remotes).unwrap();
        assert_eq!(validated[0].id, "github_copilot");
        assert!(validated[0].allows_tool("search_issues", Some(true)));
        assert!(!validated[0].allows_tool("search_issues", Some(false)));
        assert!(!validated[0].allows_tool("delete_repo", Some(true)));

        let reserved = normalize_and_validate_remotes(vec![RemoteMcpConfig {
            id: "icloud".to_string(),
            display_name: None,
            url: "https://example.com/mcp".to_string(),
            enabled: true,
            auth: RemoteAuthConfig::None,
            headers: BTreeMap::new(),
            include_tools: vec![],
            exclude_tools: vec![],
            read_only: false,
            request_timeout_secs: 10,
            catalog_ttl_secs: 60,
        }]);
        assert!(reserved.is_err());

        let reserved_bark = normalize_and_validate_remotes(vec![RemoteMcpConfig {
            id: "bark".to_string(),
            display_name: None,
            url: "https://example.com/mcp".to_string(),
            enabled: true,
            auth: RemoteAuthConfig::None,
            headers: BTreeMap::new(),
            include_tools: vec![],
            exclude_tools: vec![],
            read_only: false,
            request_timeout_secs: 10,
            catalog_ttl_secs: 60,
        }]);
        assert!(reserved_bark.is_err());
    }
}
