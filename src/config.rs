use crate::remotes::config::{
    RemoteMcpConfig, expand_env_placeholders_with, normalize_and_validate_remotes,
};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, env};
use url::Url;

pub const DEFAULT_ICLOUD_CALDAV_URL: &str = "https://caldav.icloud.com";
pub const DEFAULT_BARK_SERVER_URL: &str = "https://api.day.app";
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
    pub bark: Option<RawBarkConfigJson>,
    #[serde(default)]
    pub remotes: Option<Vec<RemoteMcpConfig>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawBarkConfigJson {
    #[serde(default)]
    pub server_url: Option<String>,
    #[serde(default)]
    pub device_key: Option<String>,
    #[serde(default)]
    pub default_title: Option<String>,
    #[serde(default)]
    pub default_group: Option<String>,
    #[serde(default)]
    pub devices: Option<BTreeMap<String, String>>,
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

#[derive(Debug, Clone)]
pub struct BarkConfig {
    pub server_url: String,
    pub device_key: Option<String>,
    pub default_title: Option<String>,
    pub default_group: Option<String>,
    /// Optional named device aliases mapping (e.g. {"iphone": "key1", "ipad": "key2"}).
    pub devices: BTreeMap<String, String>,
}

impl Default for BarkConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_BARK_SERVER_URL.to_string(),
            device_key: None,
            default_title: None,
            default_group: None,
            devices: BTreeMap::new(),
        }
    }
}

impl BarkConfig {
    pub fn is_configured(&self) -> bool {
        self.device_key.is_some() || !self.devices.is_empty()
    }

    pub fn mask_key(key: &str) -> String {
        let count = key.chars().count();
        if count > 8 {
            let prefix: String = key.chars().take(4).collect();
            let suffix: String = key.chars().skip(count - 4).collect();
            format!("{prefix}...{suffix}")
        } else {
            "***".to_string()
        }
    }

    /// Resolves target `(alias, device_key)` pairs from an optional device alias.
    /// - `None` or blank: uses primary `device_key`, or the sole/default/"iphone" entry in `devices`.
    /// - `"all"` (case-insensitive): returns all configured unique device keys.
    /// - Specific alias: exact or case-insensitive match in `devices` (or `"default"` for primary key).
    pub fn resolve_targets(&self, device: Option<&str>) -> Result<Vec<(String, String)>, String> {
        let requested = device.map(str::trim).filter(|s| !s.is_empty());

        match requested {
            None => {
                if let Some(key) = &self.device_key {
                    return Ok(vec![("default".to_string(), key.clone())]);
                }
                if self.devices.len() == 1 {
                    let (alias, key) = self.devices.iter().next().unwrap();
                    return Ok(vec![(alias.clone(), key.clone())]);
                }
                if let Some((alias, key)) = self
                    .devices
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("iphone") || k.eq_ignore_ascii_case("default"))
                {
                    return Ok(vec![(alias.clone(), key.clone())]);
                }
                if self.devices.is_empty() {
                    Err("Bark push is not configured: missing `BARK_DEVICE_KEY` (or `bark.device_key` in `MYMESH_CONFIG_JSON`)".to_string())
                } else {
                    let aliases: Vec<&str> = self.devices.keys().map(String::as_str).collect();
                    Err(format!(
                        "Multiple Bark devices configured without a default `BARK_DEVICE_KEY`; please specify `device` from: {}",
                        aliases.join(", ")
                    ))
                }
            }
            Some(target) if target.eq_ignore_ascii_case("all") => {
                let mut seen = std::collections::HashSet::new();
                let mut targets = Vec::new();
                if let Some(key) = &self.device_key
                    && seen.insert(key.clone())
                {
                    targets.push(("default".to_string(), key.clone()));
                }
                for (alias, key) in &self.devices {
                    if seen.insert(key.clone()) {
                        targets.push((alias.clone(), key.clone()));
                    }
                }
                if targets.is_empty() {
                    Err("Bark push is not configured: no device keys available".to_string())
                } else {
                    Ok(targets)
                }
            }
            Some(target) => {
                if let Some(key) = self.devices.get(target) {
                    return Ok(vec![(target.to_string(), key.clone())]);
                }
                if let Some((alias, key)) = self
                    .devices
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(target))
                {
                    return Ok(vec![(alias.clone(), key.clone())]);
                }
                if target.eq_ignore_ascii_case("default")
                    && let Some(key) = &self.device_key
                {
                    return Ok(vec![("default".to_string(), key.clone())]);
                }

                let mut available: Vec<&str> = self.devices.keys().map(String::as_str).collect();
                if self.device_key.is_some() {
                    available.insert(0, "default");
                }
                if available.is_empty() {
                    Err(format!(
                        "Unknown Bark device `{target}` and no Bark devices are configured"
                    ))
                } else {
                    Err(format!(
                        "Unknown Bark device `{target}`. Available devices: {} (or \"all\")",
                        available.join(", ")
                    ))
                }
            }
        }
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
    /// Apple iPhone push notification configuration via Bark (APNs).
    pub bark: BarkConfig,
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

        let bark_json = json_base.bark.unwrap_or_default();
        let explicit_bark_server_url =
            lookup(&["BARK_SERVER_URL"]).or_else(|| clean_opt(bark_json.server_url));
        let mut inferred_bark_server_url: Option<String> = None;

        let raw_bark_device_key = lookup(&["BARK_DEVICE_KEY", "IPHONE_BARK_KEY"])
            .or_else(|| clean_opt(bark_json.device_key));
        let bark_device_key = match raw_bark_device_key {
            Some(raw) => {
                let expanded = expand_env_placeholders_with(&raw, &get_env)?;
                let (origin, key) = parse_bark_key_or_url(&expanded)?;
                if inferred_bark_server_url.is_none() {
                    inferred_bark_server_url = origin;
                }
                Some(key)
            }
            None => None,
        };

        let raw_bark_devices = match lookup(&["BARK_DEVICES_JSON"]) {
            Some(raw) => serde_json::from_str::<BTreeMap<String, String>>(&raw)
                .map_err(|e| format!("Failed to parse `BARK_DEVICES_JSON`: {e}"))?,
            None => bark_json.devices.unwrap_or_default(),
        };
        let mut bark_devices = BTreeMap::new();
        for (alias, raw_val) in raw_bark_devices {
            let alias = alias.trim().to_string();
            let raw_val = raw_val.trim().to_string();
            if alias.is_empty() || raw_val.is_empty() {
                continue;
            }
            let expanded = expand_env_placeholders_with(&raw_val, &get_env)?;
            let (origin, key) = parse_bark_key_or_url(&expanded)?;
            if inferred_bark_server_url.is_none() {
                inferred_bark_server_url = origin;
            }
            bark_devices.insert(alias, key);
        }

        let bark_server_url = match explicit_bark_server_url.or(inferred_bark_server_url) {
            Some(raw) => normalize_bark_server_url(&raw)?,
            None => DEFAULT_BARK_SERVER_URL.to_string(),
        };

        let bark_default_title =
            lookup(&["BARK_DEFAULT_TITLE"]).or_else(|| clean_opt(bark_json.default_title));
        let bark_default_group =
            lookup(&["BARK_DEFAULT_GROUP"]).or_else(|| clean_opt(bark_json.default_group));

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
            bark: BarkConfig {
                server_url: bark_server_url,
                device_key: bark_device_key,
                default_title: bark_default_title,
                default_group: bark_default_group,
                devices: bark_devices,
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

fn normalize_bark_server_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed)
        .map_err(|e| format!("Invalid Bark server URL `{trimmed}`: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "Unsupported Bark server URL scheme `{}` (expected http or https)",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none() {
        return Err(format!("Bark server URL `{trimmed}` has no host"));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

/// Parses either a raw Bark device key or a full Bark example URL copied from the iOS app
/// (e.g. `https://api.day.app/AbCdEfGh.../sample` -> `(Some("https://api.day.app"), "AbCdEfGh...")`).
pub fn parse_bark_key_or_url(raw: &str) -> Result<(Option<String>, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Bark device key must not be empty".to_string());
    }

    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = Url::parse(trimmed)
            .map_err(|e| format!("Invalid Bark URL `{trimmed}`: {e}"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| format!("Bark URL `{trimmed}` has no host"))?;
        let origin = match parsed.port() {
            Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
            None => format!("{}://{host}", parsed.scheme()),
        };
        let key = parsed
            .path_segments()
            .and_then(|mut segs| segs.find(|s| !s.trim().is_empty()))
            .map(|s| s.trim().to_string())
            .ok_or_else(|| {
                "Bark URL does not contain a device key path segment (expected e.g. `https://api.day.app/<device_key>`)"
                    .to_string()
            })?;
        return Ok((Some(origin), key));
    }

    let key = trimmed.trim_matches('/').to_string();
    if key.is_empty() {
        return Err("Bark device key must not be empty".to_string());
    }
    Ok((None, key))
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

    #[test]
    fn test_bark_config_url_extraction_and_env_placeholders() {
        let raw_json: RawMeshConfigJson = serde_json::from_str(
            r#"{
                "bark": {
                    "device_key": "https://my-bark.example.com:8443/AbCdEfGh12345678/这里改成你自己的推送内容",
                    "default_title": "MyMesh 提醒",
                    "default_group": "Personal",
                    "devices": {
                        "ipad": "${TEST_IPAD_BARK_KEY}"
                    }
                }
            }"#,
        )
        .unwrap();

        let mut env_map = HashMap::new();
        env_map.insert(
            "TEST_IPAD_BARK_KEY".to_string(),
            "IpAdKey987654321".to_string(),
        );

        let cfg = MeshConfig::from_sources(raw_json, |k| env_map.get(k).cloned()).unwrap();
        assert!(cfg.bark.is_configured());
        assert_eq!(cfg.bark.server_url, "https://my-bark.example.com:8443");
        assert_eq!(cfg.bark.device_key.as_deref(), Some("AbCdEfGh12345678"));
        assert_eq!(cfg.bark.default_title.as_deref(), Some("MyMesh 提醒"));
        assert_eq!(cfg.bark.default_group.as_deref(), Some("Personal"));
        assert_eq!(
            cfg.bark.devices.get("ipad").map(String::as_str),
            Some("IpAdKey987654321")
        );

        let default_targets = cfg.bark.resolve_targets(None).unwrap();
        assert_eq!(
            default_targets,
            vec![("default".to_string(), "AbCdEfGh12345678".to_string())]
        );

        let ipad_targets = cfg.bark.resolve_targets(Some("IPAD")).unwrap();
        assert_eq!(
            ipad_targets,
            vec![("ipad".to_string(), "IpAdKey987654321".to_string())]
        );

        let all_targets = cfg.bark.resolve_targets(Some("all")).unwrap();
        assert_eq!(all_targets.len(), 2);
        assert_eq!(BarkConfig::mask_key("AbCdEfGh12345678"), "AbCd...5678");
        assert_eq!(BarkConfig::mask_key("short"), "***");

        // Explicit BARK_SERVER_URL and BARK_DEVICE_KEY override JSON values
        env_map.insert(
            "BARK_SERVER_URL".to_string(),
            "https://api.day.app/".to_string(),
        );
        env_map.insert("BARK_DEVICE_KEY".to_string(), "OverrideKey999999".to_string());
        let cfg_override =
            MeshConfig::from_sources(RawMeshConfigJson::default(), |k| env_map.get(k).cloned())
                .unwrap();
        assert_eq!(cfg_override.bark.server_url, "https://api.day.app");
        assert_eq!(
            cfg_override.bark.device_key.as_deref(),
            Some("OverrideKey999999")
        );
    }
}
