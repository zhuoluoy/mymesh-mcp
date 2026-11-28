use super::config::{RemoteAuthConfig, RemoteMcpConfig, default_origin_audience, expand_env_placeholders};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::{
    model::ClientJsonRpcMessage,
    transport::streamable_http_client::{
        SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
        StreamableHttpResponseLimits,
    },
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    env,
    io::Error as IoError,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::RwLock;

const DEFAULT_METADATA_BASE_URL: &str = "http://metadata.google.internal";
const OIDC_REFRESH_MARGIN: Duration = Duration::from_secs(300);
const ACCESS_TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
struct CachedBearerToken {
    token: String,
    expires_at: Instant,
}

#[derive(Debug, Deserialize)]
struct MetadataAccessTokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

fn default_expires_in() -> u64 {
    3600
}

#[derive(Debug, Deserialize)]
struct JwtExpClaims {
    exp: Option<u64>,
}

/// Resolves dynamic upstream credentials & headers (including cached GCP Metadata OIDC / OAuth2 tokens).
pub struct UpstreamAuthResolver {
    remote_id: String,
    remote_url: String,
    auth: RemoteAuthConfig,
    raw_headers: std::collections::BTreeMap<String, String>,
    metadata_http: reqwest::Client,
    cached_token: RwLock<Option<CachedBearerToken>>,
}

impl UpstreamAuthResolver {
    pub fn new(config: &RemoteMcpConfig) -> Result<Self, String> {
        // Metadata server requests are link-local (`metadata.google.internal` / `169.254.169.254`)
        // and must never be routed through `HTTP_PROXY` / `HTTPS_PROXY`.
        let metadata_http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| format!("Failed to build metadata HTTP client: {e}"))?;

        Ok(Self {
            remote_id: config.id.clone(),
            remote_url: config.url.clone(),
            auth: config.auth.clone(),
            raw_headers: config.headers.clone(),
            metadata_http,
            cached_token: RwLock::new(None),
        })
    }

    pub async fn resolve_auth_and_headers(
        &self,
        base_auth: Option<String>,
        mut custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(Option<String>, HashMap<HeaderName, HeaderValue>), String> {
        // 1. Expand and attach configured static/interpolated custom headers
        for (raw_name, raw_val) in &self.raw_headers {
            let expanded = expand_env_placeholders(raw_val).map_err(|e| {
                format!("Remote `{}` header `{raw_name}` error: {e}", self.remote_id)
            })?;
            let header_name = HeaderName::from_bytes(raw_name.trim().as_bytes()).map_err(|e| {
                format!(
                    "Remote `{}` invalid header name `{raw_name}`: {e}",
                    self.remote_id
                )
            })?;
            let header_val = HeaderValue::from_str(&expanded).map_err(|e| {
                format!(
                    "Remote `{}` invalid header value for `{raw_name}`: {e}",
                    self.remote_id
                )
            })?;
            custom_headers.insert(header_name, header_val);
        }

        // 2. Resolve authentication mode
        let resolved_auth = match &self.auth {
            RemoteAuthConfig::None => base_auth,
            RemoteAuthConfig::Bearer { token, token_env } => {
                let raw = if let Some(env_key) = token_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    env::var(env_key)
                        .ok()
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| {
                            format!(
                                "Remote `{}` missing Bearer token env var `{env_key}`",
                                self.remote_id
                            )
                        })?
                } else if let Some(inline) = token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    expand_env_placeholders(inline)
                        .map_err(|e| format!("Remote `{}` Bearer token error: {e}", self.remote_id))?
                } else {
                    return Err(format!(
                        "Remote `{}` has `auth.type = \"bearer\"` without `token` or `token_env`",
                        self.remote_id
                    ));
                };

                let stripped = raw
                    .strip_prefix("Bearer ")
                    .or_else(|| raw.strip_prefix("bearer "))
                    .unwrap_or(&raw)
                    .trim()
                    .to_string();
                Some(stripped)
            }
            RemoteAuthConfig::GoogleIdToken {
                audience,
                metadata_base_url,
            } => {
                let aud = match audience.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(explicit) => expand_env_placeholders(explicit)?,
                    None => default_origin_audience(&self.remote_url)?,
                };
                let base = resolve_metadata_base_url(metadata_base_url.as_deref());
                let tok = self.fetch_or_get_cached_oidc_token(&base, &aud).await?;
                Some(tok)
            }
            RemoteAuthConfig::GoogleAccessToken {
                quota_project,
                metadata_base_url,
            } => {
                if let Some(qp) = quota_project
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let expanded_qp = expand_env_placeholders(qp)?;
                    let hv = HeaderValue::from_str(&expanded_qp).map_err(|e| {
                        format!("Invalid `quota_project` header value `{expanded_qp}`: {e}")
                    })?;
                    custom_headers.insert(HeaderName::from_static("x-goog-user-project"), hv);
                }
                let base = resolve_metadata_base_url(metadata_base_url.as_deref());
                let tok = self.fetch_or_get_cached_access_token(&base).await?;
                Some(tok)
            }
        };

        Ok((resolved_auth, custom_headers))
    }

    async fn fetch_or_get_cached_oidc_token(
        &self,
        metadata_base: &str,
        audience: &str,
    ) -> Result<String, String> {
        {
            let guard = self.cached_token.read().await;
            if let Some(cached) = guard.as_ref()
                && Instant::now() < cached.expires_at
            {
                return Ok(cached.token.clone());
            }
        }

        let mut write_guard = self.cached_token.write().await;
        if let Some(cached) = write_guard.as_ref()
            && Instant::now() < cached.expires_at
        {
            return Ok(cached.token.clone());
        }

        let mut url = url::Url::parse(&format!(
            "{}/computeMetadata/v1/instance/service-accounts/default/identity",
            metadata_base.trim_end_matches('/')
        ))
        .map_err(|e| format!("Invalid metadata URL: {e}"))?;
        url.query_pairs_mut()
            .append_pair("audience", audience)
            .append_pair("format", "full");

        let resp = self
            .metadata_http
            .get(url)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(|e| {
                format!(
                    "Failed to query GCP Metadata Server for OIDC ID token (remote `{}`): {e}",
                    self.remote_id
                )
            })?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "GCP Metadata Server returned HTTP {status} for OIDC ID token (remote `{}`): {body}",
                self.remote_id
            ));
        }

        let jwt = body.trim().to_string();
        let ttl = compute_jwt_cache_ttl(&jwt);
        *write_guard = Some(CachedBearerToken {
            token: jwt.clone(),
            expires_at: Instant::now() + ttl,
        });

        Ok(jwt)
    }

    async fn fetch_or_get_cached_access_token(&self, metadata_base: &str) -> Result<String, String> {
        {
            let guard = self.cached_token.read().await;
            if let Some(cached) = guard.as_ref()
                && Instant::now() < cached.expires_at
            {
                return Ok(cached.token.clone());
            }
        }

        let mut write_guard = self.cached_token.write().await;
        if let Some(cached) = write_guard.as_ref()
            && Instant::now() < cached.expires_at
        {
            return Ok(cached.token.clone());
        }

        let url = format!(
            "{}/computeMetadata/v1/instance/service-accounts/default/token",
            metadata_base.trim_end_matches('/')
        );

        let resp = self
            .metadata_http
            .get(&url)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .map_err(|e| {
                format!(
                    "Failed to query GCP Metadata Server for OAuth access token (remote `{}`): {e}",
                    self.remote_id
                )
            })?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "GCP Metadata Server returned HTTP {status} for access token (remote `{}`): {body}",
                self.remote_id
            ));
        }

        let parsed: MetadataAccessTokenResponse = resp.json().await.map_err(|e| {
            format!(
                "Failed to decode GCP Metadata access token JSON (remote `{}`): {e}",
                self.remote_id
            )
        })?;

        let ttl = Duration::from_secs(parsed.expires_in)
            .checked_sub(ACCESS_TOKEN_REFRESH_MARGIN)
            .unwrap_or(Duration::from_secs(30));

        *write_guard = Some(CachedBearerToken {
            token: parsed.access_token.clone(),
            expires_at: Instant::now() + ttl,
        });

        Ok(parsed.access_token)
    }
}

fn resolve_metadata_base_url(override_url: Option<&str>) -> String {
    if let Some(u) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return u.to_string();
    }
    if let Ok(host) = env::var("GCE_METADATA_HOST") {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                return trimmed.to_string();
            }
            return format!("http://{trimmed}");
        }
    }
    DEFAULT_METADATA_BASE_URL.to_string()
}

fn compute_jwt_cache_ttl(jwt: &str) -> Duration {
    let mut parts = jwt.split('.');
    let _header = parts.next();
    let Some(payload_b64) = parts.next() else {
        return Duration::from_secs(3000);
    };

    let Ok(decoded) = URL_SAFE_NO_PAD.decode(payload_b64) else {
        return Duration::from_secs(3000);
    };
    let Ok(claims) = serde_json::from_slice::<JwtExpClaims>(&decoded) else {
        return Duration::from_secs(3000);
    };
    let Some(exp_secs) = claims.exp else {
        return Duration::from_secs(3000);
    };

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let remaining = exp_secs.saturating_sub(now_secs);
    Duration::from_secs(remaining)
        .checked_sub(OIDC_REFRESH_MARGIN)
        .unwrap_or(Duration::from_secs(15))
}

/// Thin wrapper around `reqwest::Client` implementing `rmcp`'s `StreamableHttpClient`
/// so dynamic credentials (like rotating GCP OIDC / OAuth2 tokens) are injected per HTTP call.
#[derive(Clone)]
pub struct DynamicAuthHttpClient {
    inner: reqwest::Client,
    resolver: Arc<UpstreamAuthResolver>,
}

impl DynamicAuthHttpClient {
    pub fn new(inner: reqwest::Client, resolver: Arc<UpstreamAuthResolver>) -> Self {
        Self { inner, resolver }
    }
}

impl StreamableHttpClient for DynamicAuthHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let (auth, headers) = self
            .resolver
            .resolve_auth_and_headers(auth_header, custom_headers)
            .await
            .map_err(|e| StreamableHttpError::Io(IoError::other(e)))?;

        self.inner
            .post_message(uri, message, session_id, auth, headers)
            .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let (auth, headers) = self
            .resolver
            .resolve_auth_and_headers(auth_header, custom_headers)
            .await
            .map_err(|e| StreamableHttpError::Io(IoError::other(e)))?;

        self.inner
            .post_message_with_max_sse_event_size(
                uri,
                message,
                session_id,
                auth,
                headers,
                max_sse_event_size,
            )
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let (auth, headers) = self
            .resolver
            .resolve_auth_and_headers(auth_header, custom_headers)
            .await
            .map_err(|e| StreamableHttpError::Io(IoError::other(e)))?;

        self.inner
            .post_message_with_response_limits(uri, message, session_id, auth, headers, limits)
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        let (auth, headers) = self
            .resolver
            .resolve_auth_and_headers(auth_header, custom_headers)
            .await
            .map_err(|e| StreamableHttpError::Io(IoError::other(e)))?;

        self.inner
            .delete_session(uri, session_id, auth, headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<sse_stream::Sse, SseError>>, StreamableHttpError<Self::Error>>
    {
        let (auth, headers) = self
            .resolver
            .resolve_auth_and_headers(auth_header, custom_headers)
            .await
            .map_err(|e| StreamableHttpError::Io(IoError::other(e)))?;

        self.inner
            .get_stream(uri, session_id, last_event_id, auth, headers)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<sse_stream::Sse, SseError>>, StreamableHttpError<Self::Error>>
    {
        let (auth, headers) = self
            .resolver
            .resolve_auth_and_headers(auth_header, custom_headers)
            .await
            .map_err(|e| StreamableHttpError::Io(IoError::other(e)))?;

        self.inner
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth,
                headers,
                max_sse_event_size,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::Query,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::get,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_gcp_metadata_oidc_and_access_token_caching() {
        crate::install_crypto_provider();
        let hits = Arc::new(AtomicUsize::new(0));

        let app = Router::new()
            .route(
                "/computeMetadata/v1/instance/service-accounts/default/identity",
                get({
                    let hits = hits.clone();
                    move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let hits = hits.clone();
                        async move {
                            assert_eq!(
                                headers.get("Metadata-Flavor").and_then(|v| v.to_str().ok()),
                                Some("Google")
                            );
                            assert_eq!(
                                q.get("audience").map(String::as_str),
                                Some("https://notes.run.app")
                            );
                            hits.fetch_add(1, Ordering::SeqCst);
                            let exp = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap()
                                .as_secs()
                                + 3600;
                            let payload = URL_SAFE_NO_PAD
                                .encode(serde_json::json!({ "exp": exp }).to_string());
                            (StatusCode::OK, format!("eyJhbGciOiJSUzI1NiJ9.{payload}.sig"))
                        }
                    }
                }),
            )
            .route(
                "/computeMetadata/v1/instance/service-accounts/default/token",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("Metadata-Flavor").and_then(|v| v.to_str().ok()),
                        Some("Google")
                    );
                    Json(serde_json::json!({
                        "access_token": "ya29.mock-access-token",
                        "expires_in": 3600,
                        "token_type": "Bearer"
                    }))
                    .into_response()
                }),
            )
            .with_state(());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let meta_base = format!("http://{addr}");

        // Test GoogleIdToken caching (2 calls -> only 1 HTTP hit)
        let oidc_cfg = RemoteMcpConfig {
            id: "notes".to_string(),
            display_name: None,
            url: "https://notes.run.app/mcp".to_string(),
            enabled: true,
            auth: RemoteAuthConfig::GoogleIdToken {
                audience: None,
                metadata_base_url: Some(meta_base.clone()),
            },
            headers: std::collections::BTreeMap::new(),
            include_tools: vec![],
            exclude_tools: vec![],
            read_only: false,
            request_timeout_secs: 10,
            catalog_ttl_secs: 60,
        };
        let resolver = UpstreamAuthResolver::new(&oidc_cfg).unwrap();
        let (tok1, _) = resolver
            .resolve_auth_and_headers(None, HashMap::new())
            .await
            .unwrap();
        let (tok2, _) = resolver
            .resolve_auth_and_headers(None, HashMap::new())
            .await
            .unwrap();
        assert_eq!(tok1, tok2);
        assert!(tok1.unwrap().starts_with("eyJ"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Test GoogleAccessToken + X-Goog-User-Project header
        let access_cfg = RemoteMcpConfig {
            id: "gcloud".to_string(),
            display_name: None,
            url: "https://cloudcli.googleapis.com/mcp".to_string(),
            enabled: true,
            auth: RemoteAuthConfig::GoogleAccessToken {
                quota_project: Some("lychee-martini".to_string()),
                metadata_base_url: Some(meta_base),
            },
            headers: std::collections::BTreeMap::new(),
            include_tools: vec![],
            exclude_tools: vec![],
            read_only: false,
            request_timeout_secs: 10,
            catalog_ttl_secs: 60,
        };
        let access_resolver = UpstreamAuthResolver::new(&access_cfg).unwrap();
        let (acc_tok, hdrs) = access_resolver
            .resolve_auth_and_headers(None, HashMap::new())
            .await
            .unwrap();
        assert_eq!(acc_tok.as_deref(), Some("ya29.mock-access-token"));
        assert_eq!(
            hdrs.get(&HeaderName::from_static("x-goog-user-project"))
                .and_then(|v| v.to_str().ok()),
            Some("lychee-martini")
        );
    }
}
