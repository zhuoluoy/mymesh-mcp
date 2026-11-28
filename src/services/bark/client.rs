use crate::config::BarkConfig;
use reqwest::StatusCode;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use std::time::Duration as StdDuration;
use thiserror::Error;
use url::Url;

#[derive(Debug, Error)]
pub enum BarkError {
    #[error("Invalid Bark URL `{0}`: {1}")]
    InvalidUrl(String, String),

    #[error("Invalid Bark push request: {0}")]
    InvalidRequest(String),

    #[error("HTTP transport error talking to Bark server: {0}")]
    Transport(#[from] reqwest::Error),

    #[error("Bark server returned HTTP {status} at {url}: {body}")]
    HttpStatus {
        status: StatusCode,
        url: String,
        body: String,
    },

    #[error("Bark API rejected push (code={code}): {message}")]
    ApiRejected { code: i64, message: String },
}

/// iOS notification interruption level supported by Bark (`active`, `timeSensitive`, `passive`, `critical`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum BarkLevel {
    /// 默认：立即亮屏提示
    #[serde(rename = "active")]
    Active,
    /// 时效性通知：可突破专注模式（Focus）直接显示
    #[serde(rename = "timeSensitive", alias = "time_sensitive")]
    TimeSensitive,
    /// 静默通知：仅加入通知中心列表，不亮屏不响铃
    #[serde(rename = "passive")]
    Passive,
    /// 紧急警告：忽略静音开关和勿扰模式强制响铃
    #[serde(rename = "critical")]
    Critical,
}

#[derive(Debug, Clone)]
pub struct BarkPushParams {
    pub device_keys: Vec<String>,
    pub target_aliases: Vec<String>,
    pub body: String,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub level: Option<BarkLevel>,
    pub url: Option<String>,
    pub copy: Option<String>,
    pub auto_copy: Option<bool>,
    pub group: Option<String>,
    pub sound: Option<String>,
    pub icon: Option<String>,
    pub badge: Option<u32>,
    pub call: Option<bool>,
    pub volume: Option<u8>,
    pub is_archive: Option<bool>,
}

#[derive(Debug, Serialize)]
struct BarkPushPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    device_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_keys: Option<Vec<String>>,
    body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    level: Option<BarkLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    copy: Option<String>,
    #[serde(rename = "autoCopy", skip_serializing_if = "Option::is_none")]
    auto_copy: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sound: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    badge: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    call: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    volume: Option<u8>,
    #[serde(rename = "isArchive", skip_serializing_if = "Option::is_none")]
    is_archive: Option<&'static str>,
}

#[derive(Debug, Deserialize)]
struct BarkApiResponse {
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    timestamp: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarkPushReceipt {
    pub status: String,
    pub server_url: String,
    pub targets: Vec<String>,
    pub masked_keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<BarkLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub api_code: i64,
    pub api_message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
}

#[derive(Clone)]
pub struct BarkClient {
    http: reqwest::Client,
    server_url: String,
}

impl BarkClient {
    pub fn new(server_url: impl Into<String>) -> Result<Self, BarkError> {
        let raw = server_url.into();
        let trimmed = raw.trim().trim_end_matches('/').to_string();
        let parsed = Url::parse(&trimmed)
            .map_err(|e| BarkError::InvalidUrl(trimmed.clone(), e.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(BarkError::InvalidUrl(
                trimmed,
                format!("unsupported scheme `{}`", parsed.scheme()),
            ));
        }

        let is_loopback = matches!(
            parsed.host_str(),
            Some("127.0.0.1" | "localhost" | "::1")
        );
        let mut builder = reqwest::Client::builder()
            .timeout(StdDuration::from_secs(15))
            .connect_timeout(StdDuration::from_secs(10))
            .user_agent(concat!("mymesh-mcp/", env!("CARGO_PKG_VERSION")));
        if is_loopback {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;

        Ok(Self {
            http,
            server_url: trimmed,
        })
    }

    pub fn push_endpoint(&self) -> String {
        format!("{}/push", self.server_url)
    }

    fn build_payload(params: &BarkPushParams) -> Result<BarkPushPayload, BarkError> {
        let body = params.body.trim();
        if body.is_empty() {
            return Err(BarkError::InvalidRequest(
                "`body` must not be empty".to_string(),
            ));
        }
        if params.device_keys.is_empty() {
            return Err(BarkError::InvalidRequest(
                "at least one Bark device key is required".to_string(),
            ));
        }

        let url = clean_opt_str(params.url.as_deref());
        if let Some(u) = &url {
            Url::parse(u).map_err(|e| {
                BarkError::InvalidRequest(format!("invalid `url` `{u}`: {e}"))
            })?;
        }

        let icon = clean_opt_str(params.icon.as_deref());
        if let Some(i) = &icon {
            let parsed_icon = Url::parse(i).map_err(|e| {
                BarkError::InvalidRequest(format!("invalid `icon` URL `{i}`: {e}"))
            })?;
            if !matches!(parsed_icon.scheme(), "http" | "https") {
                return Err(BarkError::InvalidRequest(format!(
                    "`icon` URL `{i}` must use http or https"
                )));
            }
        }

        let (device_key, device_keys) = if params.device_keys.len() == 1 {
            (Some(params.device_keys[0].clone()), None)
        } else {
            (None, Some(params.device_keys.clone()))
        };

        Ok(BarkPushPayload {
            device_key,
            device_keys,
            body: body.to_string(),
            title: clean_opt_str(params.title.as_deref()),
            subtitle: clean_opt_str(params.subtitle.as_deref()),
            level: params.level,
            url,
            copy: clean_opt_str(params.copy.as_deref()),
            auto_copy: params.auto_copy.filter(|&v| v).map(|_| "1"),
            group: clean_opt_str(params.group.as_deref()),
            sound: clean_opt_str(params.sound.as_deref()),
            icon,
            badge: params.badge,
            call: params.call.filter(|&v| v).map(|_| "1"),
            volume: params.volume.map(|v| v.min(10)),
            is_archive: params.is_archive.map(|v| if v { "1" } else { "0" }),
        })
    }

    pub async fn push(&self, params: BarkPushParams) -> Result<BarkPushReceipt, BarkError> {
        let payload = Self::build_payload(&params)?;
        let endpoint = self.push_endpoint();

        let resp = self.http.post(&endpoint).json(&payload).send().await?;
        let status = resp.status();
        let raw_body = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(BarkError::HttpStatus {
                status,
                url: endpoint,
                body: truncate_str(&raw_body, 512),
            });
        }

        let api_resp: BarkApiResponse = serde_json::from_str(&raw_body).map_err(|e| {
            BarkError::ApiRejected {
                code: -1,
                message: format!(
                    "unexpected response format from Bark server ({e}): {}",
                    truncate_str(&raw_body, 256)
                ),
            }
        })?;

        if api_resp.code != 200 {
            return Err(BarkError::ApiRejected {
                code: api_resp.code,
                message: api_resp.message,
            });
        }

        let masked_keys = params
            .device_keys
            .iter()
            .map(|k| BarkConfig::mask_key(k))
            .collect();

        Ok(BarkPushReceipt {
            status: "sent".to_string(),
            server_url: self.server_url.clone(),
            targets: params.target_aliases,
            masked_keys,
            title: payload.title,
            body: payload.body,
            level: payload.level,
            group: payload.group,
            api_code: api_resp.code,
            api_message: api_resp.message,
            timestamp: api_resp.timestamp,
        })
    }
}

fn clean_opt_str(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_push_endpoint_preserves_subpath() {
        let c1 = BarkClient::new("https://api.day.app/").unwrap();
        assert_eq!(c1.push_endpoint(), "https://api.day.app/push");

        let c2 = BarkClient::new("https://example.com/bark/").unwrap();
        assert_eq!(c2.push_endpoint(), "https://example.com/bark/push");
    }

    #[test]
    fn test_build_payload_single_and_multi_device_serialization() {
        let single = BarkClient::build_payload(&BarkPushParams {
            device_keys: vec!["KeyPrimary12345".to_string()],
            target_aliases: vec!["default".to_string()],
            body: "验证码 8842".to_string(),
            title: Some("登录验证".to_string()),
            subtitle: Some("安全提醒".to_string()),
            level: Some(BarkLevel::TimeSensitive),
            url: Some("shortcuts://run-shortcut?name=Test".to_string()),
            copy: Some("8842".to_string()),
            auto_copy: Some(true),
            group: Some("Auth".to_string()),
            sound: Some("bell".to_string()),
            icon: Some("https://example.com/icon.png".to_string()),
            badge: Some(2),
            call: Some(true),
            volume: Some(15),
            is_archive: Some(true),
        })
        .unwrap();

        let json = serde_json::to_value(&single).unwrap();
        assert_eq!(json["device_key"], "KeyPrimary12345");
        assert!(json.get("device_keys").is_none());
        assert_eq!(json["level"], "timeSensitive");
        assert_eq!(json["autoCopy"], "1");
        assert_eq!(json["call"], "1");
        assert_eq!(json["isArchive"], "1");
        assert_eq!(json["volume"], 10);
        assert_eq!(json["badge"], 2);

        let multi = BarkClient::build_payload(&BarkPushParams {
            device_keys: vec!["Key1".to_string(), "Key2".to_string()],
            target_aliases: vec!["iphone".to_string(), "ipad".to_string()],
            body: "Broadcast".to_string(),
            title: None,
            subtitle: None,
            level: None,
            url: None,
            copy: None,
            auto_copy: Some(false),
            group: None,
            sound: None,
            icon: None,
            badge: None,
            call: None,
            volume: None,
            is_archive: Some(false),
        })
        .unwrap();
        let multi_json = serde_json::to_value(&multi).unwrap();
        assert!(multi_json.get("device_key").is_none());
        assert_eq!(multi_json["device_keys"], serde_json::json!(["Key1", "Key2"]));
        assert!(multi_json.get("autoCopy").is_none());
        assert_eq!(multi_json["isArchive"], "0");
    }

    #[test]
    fn test_build_payload_rejects_empty_body() {
        let err = BarkClient::build_payload(&BarkPushParams {
            device_keys: vec!["Key1".to_string()],
            target_aliases: vec!["default".to_string()],
            body: "   ".to_string(),
            title: None,
            subtitle: None,
            level: None,
            url: None,
            copy: None,
            auto_copy: None,
            group: None,
            sound: None,
            icon: None,
            badge: None,
            call: None,
            volume: None,
            is_archive: None,
        })
        .unwrap_err();
        assert!(matches!(err, BarkError::InvalidRequest(_)));
    }
}
