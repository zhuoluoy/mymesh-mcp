use crate::remotes::config::{RemoteMcpConfig, normalize_and_validate_remotes};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::env;

pub const DEFAULT_ICLOUD_CALDAV_URL: &str = "https://caldav.icloud.com";
pub const DEFAULT_TIMEZONE_NAME: &str = "Asia/Shanghai";

/// JSON schema supported by `MYMESH_CONFIG_JSON` (e.g. mounted from a single
/// Google Cloud Secret Manager secret containing all personal service accounts
/// and mounted Remote Sub-MCP servers).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawMeshConfigJson {
    #[serde(default)]
    pub auth_token: Option<String>,
    #[serde(default)]
    pub default_timezone: Option<String>,
    #[serde(default)]
    pub allowed_hosts: Option<Vec<String>>,
    #[serde(default)]
    pub stateful_sessions: Option<bool>,
    #[serde(default)]
    pub icloud: Option<RawICloudConfigJson>,
    #[serde(default)]
    pub remotes: Option<Vec<RemoteMcpConfig>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawICloudConfigJson {
    #[serde(default)]
    pub caldav_url: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub family_calendar: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ICloudCredentials {
    pub caldav_url: String,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone)]
pub struct ICloudConfig {
    pub caldav_url: String,
    pub username: Option<String>,
    pub password: Option<String>,
    /// Optional custom keyword/name for the family shared calendar.
    /// Defaults to matching `"Family"` or `"家庭"` when `None`.
    pub family_calendar: Option<String>,
}

impl Default for ICloudConfig {
    fn default() -> Self {
        Self {
            caldav_url: DEFAULT_ICLOUD_CALDAV_URL.to_string(),
            username: None,
            password: None,
            family_calendar: None,
        }
    }
}

impl ICloudConfig {
    pub fn is_configured(&self) -> bool {
        self.username.is_some() && self.password.is_some()
    }

    pub fn credentials(&self) -> Result<ICloudCredentials, String> {
        let username = self.username.clone().ok_or_else(|| {
            "Missing iCloud username (`ICLOUD_USERNAME` or `icloud.username` in `MYMESH_CONFIG_JSON`)"
                .to_string()
        })?;
        let password = self.password.clone().ok_or_else(|| {
            "Missing iCloud App-Specific Password (`ICLOUD_PASSWORD` / `ICLOUD_APP_PASSWORD` or `icloud.password` in `MYMESH_CONFIG_JSON`)"
                .to_string()
        })?;
        Ok(ICloudCredentials {
            caldav_url: self.caldav_url.clone(),
            username,
            password,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatusReport {
    pub service: &'static str,
    pub display_name: &'static str,
    pub enabled: bool,
    pub tools: Vec<&'static str>,
    pub config_hint: &'static str,
}

#[derive(Debug, Clone)]
pub struct MeshConfig {
    pub host: String,
    pub port: u16,
    pub default_timezone: Tz,
    /// Optional Bearer token required on `/mcp` requests.
    pub auth_token: Option<String>,
    /// Optional comma-separated list of allowed `Host` headers.
    /// Empty disables host allowlist so Cloud Run `*.run.app` domains work out of the box.
    pub allowed_hosts: Vec<String>,
    /// Whether legacy MCP clients use in-memory session state (`false` recommended on Cloud Run).
    pub stateful_sessions: bool,
    /// Apple iCloud service configuration (Calendar / future Reminders & Contacts).
    pub icloud: ICloudConfig,
    /// Declarative list of mounted Remote Sub-MCP servers.
    pub remotes: Vec<RemoteMcpConfig>,
}

impl MeshConfig {
    pub fn from_env() -> Result<Self, String> {
        let json_base: RawMeshConfigJson = match non_empty_env("MYMESH_CONFIG_JSON") {
            Some(raw) => serde_json::from_str(&raw)
                .map_err(|e| format!("Failed to parse `MYMESH_CONFIG_JSON`: {e}"))?,
            None => RawMeshConfigJson::default(),
        };

        Self::from_sources(json_base, |key| env::var(key).ok())
    }

    /// Testable builder combining `MYMESH_CONFIG_JSON` base values with per-variable env overrides.
    pub fn from_sources<F>(json_base: RawMeshConfigJson, get_env: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let lookup = |keys: &[&str]| -> Option<String> {
            for k in keys {
                if let Some(val) = get_env(k).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
                {
                    return Some(val);
                }
            }
            None
        };

        let host = lookup(&["HOST"]).unwrap_or_else(|| "0.0.0.0".to_string());
        let port = lookup(&["PORT"])
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(8080);

        let tz_raw = lookup(&["DEFAULT_TIMEZONE", "MYMESH_TIMEZONE"])
            .or_else(|| clean_opt(json_base.default_timezone))
            .unwrap_or_else(|| DEFAULT_TIMEZONE_NAME.to_string());

        let default_timezone = tz_raw.parse::<Tz>().unwrap_or_else(|_| {
            tracing::warn!(
                timezone = %tz_raw,
                fallback = DEFAULT_TIMEZONE_NAME,
                "Invalid DEFAULT_TIMEZONE, falling back to default"
            );
            chrono_tz::Asia::Shanghai
        });

        let auth_token = lookup(&["MYMESH_AUTH_TOKEN", "MCP_AUTH_TOKEN"])
            .or_else(|| clean_opt(json_base.auth_token));

        let allowed_hosts = lookup(&["MYMESH_ALLOWED_HOSTS", "MCP_ALLOWED_HOSTS"])
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .or_else(|| {
                json_base.allowed_hosts.map(|list| {
                    list.into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
            })
            .unwrap_or_default();

        let stateful_sessions = lookup(&["MYMESH_STATEFUL", "MCP_STATEFUL"])
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .or(json_base.stateful_sessions)
            .unwrap_or(false);

        let icloud_json = json_base.icloud.unwrap_or_default();
        let icloud_url = lookup(&["ICLOUD_CALDAV_URL", "CALDAV_URL"])
            .or_else(|| clean_opt(icloud_json.caldav_url))
            .unwrap_or_else(|| DEFAULT_ICLOUD_CALDAV_URL.to_string());

        let icloud_username = lookup(&["ICLOUD_USERNAME", "CALDAV_USERNAME"])
            .or_else(|| clean_opt(icloud_json.username));

        let icloud_password =
            lookup(&["ICLOUD_PASSWORD", "ICLOUD_APP_PASSWORD", "CALDAV_PASSWORD"])
                .or_else(|| clean_opt(icloud_json.password));

        let icloud_family_calendar = lookup(&["ICLOUD_FAMILY_CALENDAR", "CALDAV_FAMILY_CALENDAR"])
            .or_else(|| clean_opt(icloud_json.family_calendar));

        let raw_remotes = match lookup(&["MYMESH_REMOTES_JSON"]) {
            Some(remotes_str) => serde_json::from_str::<Vec<RemoteMcpConfig>>(&remotes_str)
                .map_err(|e| format!("Failed to parse `MYMESH_REMOTES_JSON`: {e}"))?,
            None => json_base.remotes.unwrap_or_default(),
        };
        let remotes = normalize_and_validate_remotes(raw_remotes)?;

        Ok(Self {
            host,
            port,
            default_timezone,
            auth_token,
            allowed_hosts,
            stateful_sessions,
            icloud: ICloudConfig {
                caldav_url: icloud_url,
                username: icloud_username,
                password: icloud_password,
                family_calendar: icloud_family_calendar,
            },
            remotes,
        })
    }

    pub fn service_statuses(&self) -> Vec<ServiceStatusReport> {
        crate::services::collect_service_statuses(self)
    }

    pub fn enabled_service_names(&self) -> Vec<&'static str> {
        self.service_statuses()
            .into_iter()
            .filter(|s| s.enabled)
            .map(|s| s.service)
            .collect()
    }

    pub fn enabled_remote_ids(&self) -> Vec<String> {
        self.remotes
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.id.clone())
            .collect()
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn clean_opt(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_config_json_and_env_override_with_remotes() {
        let raw_json: RawMeshConfigJson = serde_json::from_str(
            r#"{
                "auth_token": "json-token",
                "default_timezone": "UTC",
                "icloud": {
                    "username": "json_user@icloud.com",
                    "password": "json-password",
                    "family_calendar": "Family"
                },
                "remotes": [
                    {
                        "id": "github",
                        "url": "https://api.githubcopilot.com/mcp/",
                        "auth": { "type": "bearer", "token_env": "GITHUB_PAT" }
                    }
                ]
            }"#,
        )
        .unwrap();

        let mut env_map = HashMap::new();
        env_map.insert("ICLOUD_PASSWORD".to_string(), "env-override-pass".to_string());
        env_map.insert("DEFAULT_TIMEZONE".to_string(), "Asia/Shanghai".to_string());

        let cfg = MeshConfig::from_sources(raw_json, |k| env_map.get(k).cloned()).unwrap();
        assert_eq!(cfg.auth_token.as_deref(), Some("json-token"));
        assert_eq!(cfg.default_timezone, chrono_tz::Asia::Shanghai);
        assert_eq!(cfg.icloud.username.as_deref(), Some("json_user@icloud.com"));
        assert_eq!(cfg.icloud.password.as_deref(), Some("env-override-pass"));
        assert_eq!(cfg.remotes.len(), 1);
        assert_eq!(cfg.remotes[0].id, "github");
    }
}
