use crate::config::OAuthConfig;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD},
};
use ring::{digest, hmac};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;
use uuid::Uuid;

const AUTH_REQUEST_TTL_SECS: u64 = 600;
const AUTH_CODE_TTL_SECS: u64 = 300;
const MAX_FAILED_LOGIN_ATTEMPTS: usize = 10;
const LOGIN_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const FAILED_LOGIN_BACKOFF: Duration = Duration::from_millis(250);

const PREFIX_DCR_CLIENT: &str = "dcr";
const PREFIX_AUTH_REQ: &str = "req";
const PREFIX_AUTH_CODE: &str = "mmc";
const PREFIX_ACCESS_TOKEN: &str = "mma";
const PREFIX_REFRESH_TOKEN: &str = "mmr";

const TRUSTED_GOOGLE_REDIRECT_HOSTS: &[&str] = &[
    "oauth-redirect.googleusercontent.com",
    "oauth-redirect-sandbox.googleusercontent.com",
    "gemini.google.com",
    "vertexaisearch.cloud.google.com",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DcrClientClaims {
    redirect_uris: Vec<String>,
    auth_method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_name: Option<String>,
    iat: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AuthRequestClaims {
    cid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cname: Option<String>,
    ruri: String,
    cc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    st: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    res: Option<String>,
    exp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AuthCodeClaims {
    jti: String,
    cid: String,
    ruri: String,
    cc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    res: Option<String>,
    exp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenClaims {
    jti: String,
    cid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    res: Option<String>,
    iat: u64,
    exp: u64,
}

#[derive(Debug, Deserialize)]
struct DcrRegisterRequest {
    #[serde(default)]
    redirect_uris: Vec<String>,
    #[serde(default)]
    client_name: Option<String>,
    #[serde(default)]
    grant_types: Option<Vec<String>>,
    #[serde(default)]
    response_types: Option<Vec<String>>,
    #[serde(default)]
    token_endpoint_auth_method: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthorizeQuery {
    #[serde(default)]
    response_type: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    code_challenge: Option<String>,
    #[serde(default)]
    code_challenge_method: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    resource: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct TokenBody {
    #[serde(default)]
    grant_type: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    code_verifier: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
}

/// Stateless single-user OAuth 2.1 + MCP Authorization engine backed by domain-separated
/// HMAC-SHA256 keys (`ring`), designed for Cloud Run scale-to-zero and multi-instance deployments.
pub struct OAuthEngine {
    config: OAuthConfig,
    password: String,
    dcr_client_key: hmac::Key,
    dcr_secret_key: hmac::Key,
    auth_req_key: hmac::Key,
    auth_code_key: hmac::Key,
    access_token_key: hmac::Key,
    refresh_token_key: hmac::Key,
    used_auth_codes: Mutex<HashMap<String, u64>>,
    failed_logins: Mutex<VecDeque<Instant>>,
}

impl OAuthEngine {
    pub fn new(config: OAuthConfig) -> Result<Self, String> {
        let password = config
            .password
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "OAuth 2.1 requires a configured password or `MYMESH_AUTH_TOKEN`".to_string()
            })?;

        let signing_secret = config
            .signing_secret
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| password.clone());

        let master = hmac::Key::new(hmac::HMAC_SHA256, signing_secret.as_bytes());
        Ok(Self {
            config,
            password,
            dcr_client_key: derive_subkey(&master, b"mymesh-oauth-v1:dcr-client"),
            dcr_secret_key: derive_subkey(&master, b"mymesh-oauth-v1:dcr-secret"),
            auth_req_key: derive_subkey(&master, b"mymesh-oauth-v1:auth-req"),
            auth_code_key: derive_subkey(&master, b"mymesh-oauth-v1:auth-code"),
            access_token_key: derive_subkey(&master, b"mymesh-oauth-v1:access-token"),
            refresh_token_key: derive_subkey(&master, b"mymesh-oauth-v1:refresh-token"),
            used_auth_codes: Mutex::new(HashMap::new()),
            failed_logins: Mutex::new(VecDeque::new()),
        })
    }

    pub fn verify_access_token(&self, token: &str) -> bool {
        if !token.starts_with(PREFIX_ACCESS_TOKEN) {
            return false;
        }
        let Ok(claims) =
            verify_compact::<TokenClaims>(PREFIX_ACCESS_TOKEN, &self.access_token_key, token)
        else {
            return false;
        };
        now_unix_secs() < claims.exp
    }

    pub fn resolve_public_origin(&self, headers: &HeaderMap) -> String {
        if let Some(explicit) = &self.config.public_url {
            return explicit.clone();
        }

        let host = header_first_token(headers, "x-forwarded-host")
            .or_else(|| header_first_token(headers, "host"))
            .filter(|h| is_safe_host_header(h))
            .unwrap_or_else(|| "localhost:8080".to_string());

        let scheme = match header_first_token(headers, "x-forwarded-proto")
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("https") => "https",
            Some("http") => "http",
            _ => {
                if std::env::var("K_SERVICE").is_ok() && !is_loopback_host(&host) {
                    "https"
                } else {
                    "http"
                }
            }
        };

        format!("{scheme}://{host}")
    }

    fn verify_password(&self, provided: &str) -> bool {
        constant_time_str_eq(provided, &self.password)
    }

    fn is_rate_limited(&self) -> bool {
        let now = Instant::now();
        let mut guard = self.failed_logins.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(&front) = guard.front() {
            if now.duration_since(front) >= LOGIN_RATE_LIMIT_WINDOW {
                guard.pop_front();
            } else {
                break;
            }
        }
        guard.len() >= MAX_FAILED_LOGIN_ATTEMPTS
    }

    fn record_failed_login(&self) {
        let now = Instant::now();
        let mut guard = self.failed_logins.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(&front) = guard.front() {
            if now.duration_since(front) >= LOGIN_RATE_LIMIT_WINDOW {
                guard.pop_front();
            } else {
                break;
            }
        }
        guard.push_back(now);
    }

    fn clear_failed_logins(&self) {
        let mut guard = self.failed_logins.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    fn consume_auth_code_jti(&self, jti: &str, exp: u64) -> bool {
        let now = now_unix_secs();
        let mut guard = self
            .used_auth_codes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, v| *v > now);
        if guard.contains_key(jti) {
            return false;
        }
        guard.insert(jti.to_string(), exp);
        true
    }

    fn derive_dcr_secret(&self, client_id: &str) -> String {
        let sig = hmac::sign(&self.dcr_secret_key, client_id.as_bytes());
        URL_SAFE_NO_PAD.encode(sig.as_ref())
    }

    fn validate_client_and_redirect(
        &self,
        client_id: &str,
        redirect_uri: &str,
    ) -> Result<Option<String>, &'static str> {
        if client_id.starts_with(&format!("{PREFIX_DCR_CLIENT}.")) {
            let claims = verify_compact::<DcrClientClaims>(
                PREFIX_DCR_CLIENT,
                &self.dcr_client_key,
                client_id,
            )
            .map_err(|_| "Invalid or unrecognized dynamic client_id")?;

            if !claims.redirect_uris.iter().any(|u| u == redirect_uri) {
                return Err("redirect_uri does not match the registered client redirect_uris");
            }
            return Ok(claims.client_name);
        }

        let is_static_client = client_id == self.config.client_id;
        let is_cimd_client =
            Url::parse(client_id).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some());

        if !is_static_client && !is_cimd_client {
            return Err("Unknown client_id");
        }

        if !self.is_trusted_static_redirect_uri(redirect_uri) {
            return Err("redirect_uri is not on the allowed list");
        }

        let display = if is_static_client {
            Some("Google Gemini".to_string())
        } else {
            Url::parse(client_id)
                .ok()
                .and_then(|u| u.host_str().map(ToOwned::to_owned))
        };
        Ok(display)
    }

    fn is_trusted_static_redirect_uri(&self, raw: &str) -> bool {
        if !is_valid_dcr_redirect_uri(raw) {
            return false;
        }
        let Ok(parsed) = Url::parse(raw) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };

        if is_loopback_host(host)
            || TRUSTED_GOOGLE_REDIRECT_HOSTS
                .iter()
                .any(|allowed| host.eq_ignore_ascii_case(allowed))
        {
            return true;
        }

        self.config
            .allowed_redirect_uris
            .iter()
            .any(|prefix| raw == prefix || raw.starts_with(prefix))
    }

    fn authenticate_token_client(
        &self,
        expected_client_id: &str,
        provided_client_id: Option<&str>,
        provided_client_secret: Option<&str>,
    ) -> Result<(), (&'static str, &'static str)> {
        if let Some(cid) = provided_client_id
            && cid != expected_client_id
        {
            return Err(("invalid_grant", "client_id does not match the issued grant"));
        }

        if expected_client_id.starts_with(&format!("{PREFIX_DCR_CLIENT}.")) {
            let claims = verify_compact::<DcrClientClaims>(
                PREFIX_DCR_CLIENT,
                &self.dcr_client_key,
                expected_client_id,
            )
            .map_err(|_| ("invalid_client", "Invalid dynamic client_id"))?;

            if claims.auth_method != "none" {
                let Some(secret) = provided_client_secret else {
                    return Err((
                        "invalid_client",
                        "Missing client_secret for confidential client",
                    ));
                };
                let expected_secret = self.derive_dcr_secret(expected_client_id);
                if !constant_time_str_eq(secret, &expected_secret) {
                    return Err(("invalid_client", "Invalid client_secret"));
                }
            }
            return Ok(());
        }

        if expected_client_id == self.config.client_id
            && let Some(expected_secret) = self.config.client_secret.as_deref()
        {
            let Some(secret) = provided_client_secret else {
                return Err(("invalid_client", "Missing client_secret"));
            };
            if !constant_time_str_eq(secret, expected_secret) {
                return Err(("invalid_client", "Invalid client_secret"));
            }
        }

        Ok(())
    }

    fn issue_token_pair(
        &self,
        client_id: &str,
        scope: Option<String>,
        resource: Option<String>,
    ) -> Result<serde_json::Value, String> {
        let now = now_unix_secs();
        let access_claims = TokenClaims {
            jti: Uuid::new_v4().to_string(),
            cid: client_id.to_string(),
            scp: scope.clone(),
            res: resource.clone(),
            iat: now,
            exp: now.saturating_add(self.config.access_token_ttl_secs),
        };
        let refresh_claims = TokenClaims {
            jti: Uuid::new_v4().to_string(),
            cid: client_id.to_string(),
            scp: scope.clone(),
            res: resource,
            iat: now,
            exp: now.saturating_add(self.config.refresh_token_ttl_secs),
        };

        let access_token =
            sign_compact(PREFIX_ACCESS_TOKEN, &self.access_token_key, &access_claims)?;
        let refresh_token = sign_compact(
            PREFIX_REFRESH_TOKEN,
            &self.refresh_token_key,
            &refresh_claims,
        )?;

        Ok(serde_json::json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": self.config.access_token_ttl_secs,
            "refresh_token": refresh_token,
            "scope": scope.unwrap_or_else(|| "mcp:access".to_string()),
        }))
    }
}

pub fn build_oauth_router(engine: Arc<OAuthEngine>) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata_handler),
        )
        .route(
            "/.well-known/oauth-protected-resource/{*path}",
            get(protected_resource_metadata_handler),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata_handler),
        )
        .route(
            "/.well-known/oauth-authorization-server/{*path}",
            get(authorization_server_metadata_handler),
        )
        .route(
            "/.well-known/openid-configuration",
            get(authorization_server_metadata_handler),
        )
        .route("/oauth/register", post(register_handler))
        .route(
            "/oauth/authorize",
            get(authorize_get_handler).post(authorize_post_handler),
        )
        .route("/oauth/token", post(token_handler))
        .with_state(engine)
}

async fn protected_resource_metadata_handler(
    State(engine): State<Arc<OAuthEngine>>,
    headers: HeaderMap,
) -> Response {
    let origin = engine.resolve_public_origin(&headers);
    let body = serde_json::json!({
        "resource": format!("{origin}/mcp"),
        "authorization_servers": [origin],
        "scopes_supported": ["mcp:access", "offline_access"],
        "bearer_methods_supported": ["header"],
    });
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "public, max-age=300")],
        Json(body),
    )
        .into_response()
}

async fn authorization_server_metadata_handler(
    State(engine): State<Arc<OAuthEngine>>,
    headers: HeaderMap,
) -> Response {
    let origin = engine.resolve_public_origin(&headers);
    let body = serde_json::json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/oauth/authorize"),
        "token_endpoint": format!("{origin}/oauth/token"),
        "registration_endpoint": format!("{origin}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": [
            "none",
            "client_secret_post",
            "client_secret_basic"
        ],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": ["mcp:access", "offline_access"],
        "client_id_metadata_document_supported": true,
    });
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "public, max-age=300")],
        Json(body),
    )
        .into_response()
}

async fn register_handler(
    State(engine): State<Arc<OAuthEngine>>,
    Json(req): Json<DcrRegisterRequest>,
) -> Response {
    if req.redirect_uris.is_empty()
        || req
            .redirect_uris
            .iter()
            .any(|uri| !is_valid_dcr_redirect_uri(uri))
    {
        return oauth_json_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must be non-empty and contain only https:// or localhost http:// URIs without fragments",
        );
    }

    if let Some(grants) = &req.grant_types
        && !grants.iter().any(|g| g == "authorization_code")
    {
        return oauth_json_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "grant_types must include authorization_code",
        );
    }

    if let Some(resp_types) = &req.response_types
        && !resp_types.iter().any(|r| r == "code")
    {
        return oauth_json_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "response_types must include code",
        );
    }

    let auth_method = req
        .token_endpoint_auth_method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("none")
        .to_string();

    if !matches!(
        auth_method.as_str(),
        "none" | "client_secret_post" | "client_secret_basic"
    ) {
        return oauth_json_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Unsupported token_endpoint_auth_method",
        );
    }

    let now = now_unix_secs();
    let claims = DcrClientClaims {
        redirect_uris: req.redirect_uris.clone(),
        auth_method: auth_method.clone(),
        client_name: req.client_name.clone(),
        iat: now,
    };

    let client_id = match sign_compact(PREFIX_DCR_CLIENT, &engine.dcr_client_key, &claims) {
        Ok(id) => id,
        Err(err) => {
            return oauth_json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", &err);
        }
    };

    let mut payload = serde_json::json!({
        "client_id": client_id,
        "client_id_issued_at": now,
        "redirect_uris": req.redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": auth_method,
    });

    if let Some(name) = req.client_name {
        payload["client_name"] = serde_json::Value::String(name);
    }

    if auth_method != "none" {
        payload["client_secret"] = serde_json::Value::String(engine.derive_dcr_secret(&client_id));
        payload["client_secret_expires_at"] = serde_json::json!(0);
    }

    (
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(payload),
    )
        .into_response()
}

async fn authorize_get_handler(
    State(engine): State<Arc<OAuthEngine>>,
    headers: HeaderMap,
    Query(query): Query<AuthorizeQuery>,
) -> Response {
    if query.response_type.as_deref() != Some("code") {
        return authorize_error_page(
            StatusCode::BAD_REQUEST,
            "不支持的授权类型（仅支持 response_type=code）",
        );
    }

    let Some(client_id) = query
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return authorize_error_page(StatusCode::BAD_REQUEST, "缺少 client_id 参数");
    };

    let Some(redirect_uri) = query
        .redirect_uri
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return authorize_error_page(StatusCode::BAD_REQUEST, "缺少 redirect_uri 参数");
    };

    let client_display = match engine.validate_client_and_redirect(client_id, redirect_uri) {
        Ok(name) => name,
        Err(msg) => return authorize_error_page(StatusCode::BAD_REQUEST, msg),
    };

    let Some(code_challenge) = query
        .code_challenge
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return redirect_oauth_error(
            redirect_uri,
            query.state.as_deref(),
            "invalid_request",
            "Missing PKCE code_challenge",
        );
    };

    if query.code_challenge_method.as_deref() != Some("S256") {
        return redirect_oauth_error(
            redirect_uri,
            query.state.as_deref(),
            "invalid_request",
            "Only PKCE S256 code_challenge_method is supported",
        );
    }

    let origin = engine.resolve_public_origin(&headers);
    let normalized_resource = match query
        .resource
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(res) => match validate_resource_param(res, &origin) {
            Ok(valid) => Some(valid),
            Err(msg) => {
                return redirect_oauth_error(
                    redirect_uri,
                    query.state.as_deref(),
                    "invalid_target",
                    msg,
                );
            }
        },
        None => None,
    };

    let req_claims = AuthRequestClaims {
        cid: client_id.to_string(),
        cname: client_display,
        ruri: redirect_uri.to_string(),
        cc: code_challenge.to_string(),
        st: query.state.clone(),
        scp: query
            .scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        res: normalized_resource,
        exp: now_unix_secs().saturating_add(AUTH_REQUEST_TTL_SECS),
    };

    let req_token = match sign_compact(PREFIX_AUTH_REQ, &engine.auth_req_key, &req_claims) {
        Ok(tok) => tok,
        Err(err) => return authorize_error_page(StatusCode::INTERNAL_SERVER_ERROR, &err),
    };

    render_consent_page(StatusCode::OK, &req_claims, &req_token, None)
}

async fn authorize_post_handler(State(engine): State<Arc<OAuthEngine>>, body: Bytes) -> Response {
    let params = parse_form_params(&body);
    let Some(req_token) = params.get("req_token").map(String::as_str) else {
        return authorize_error_page(
            StatusCode::BAD_REQUEST,
            "授权会话参数缺失，请从客户端重新发起连接",
        );
    };

    let req_claims =
        match verify_compact::<AuthRequestClaims>(PREFIX_AUTH_REQ, &engine.auth_req_key, req_token)
        {
            Ok(c) if now_unix_secs() < c.exp => c,
            _ => {
                return authorize_error_page(
                    StatusCode::BAD_REQUEST,
                    "授权页面已过期或无效，请返回 Google Gemini 重新发起连接",
                );
            }
        };

    if params.get("decision").map(String::as_str) == Some("deny") {
        return redirect_oauth_error(
            &req_claims.ruri,
            req_claims.st.as_deref(),
            "access_denied",
            "User denied authorization",
        );
    }

    if engine.is_rate_limited() {
        return render_consent_page(
            StatusCode::TOO_MANY_REQUESTS,
            &req_claims,
            req_token,
            Some("尝试次数过多，请 1 分钟后再试"),
        );
    }

    let provided_password = params.get("password").map(String::as_str).unwrap_or("");
    if !engine.verify_password(provided_password) {
        engine.record_failed_login();
        tokio::time::sleep(FAILED_LOGIN_BACKOFF).await;
        return render_consent_page(
            StatusCode::UNAUTHORIZED,
            &req_claims,
            req_token,
            Some("管理口令错误，请重新输入"),
        );
    }

    engine.clear_failed_logins();

    let code_claims = AuthCodeClaims {
        jti: Uuid::new_v4().to_string(),
        cid: req_claims.cid,
        ruri: req_claims.ruri.clone(),
        cc: req_claims.cc,
        scp: req_claims.scp,
        res: req_claims.res,
        exp: now_unix_secs().saturating_add(AUTH_CODE_TTL_SECS),
    };

    let code = match sign_compact(PREFIX_AUTH_CODE, &engine.auth_code_key, &code_claims) {
        Ok(c) => c,
        Err(err) => return authorize_error_page(StatusCode::INTERNAL_SERVER_ERROR, &err),
    };

    let Ok(mut target) = Url::parse(&req_claims.ruri) else {
        return authorize_error_page(StatusCode::BAD_REQUEST, "无效的回调地址");
    };
    {
        let mut qp = target.query_pairs_mut();
        qp.append_pair("code", &code);
        if let Some(state) = &req_claims.st {
            qp.append_pair("state", state);
        }
    }

    redirect_location_response(target.as_str())
}

async fn token_handler(
    State(engine): State<Arc<OAuthEngine>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let parsed_body = match parse_token_body(&headers, &body) {
        Ok(b) => b,
        Err(msg) => return oauth_json_error(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };

    let basic_creds = match extract_basic_auth(&headers) {
        Ok(c) => c,
        Err(msg) => return oauth_json_error(StatusCode::UNAUTHORIZED, "invalid_client", msg),
    };

    let (effective_client_id, effective_client_secret) = match (basic_creds, &parsed_body.client_id)
    {
        (Some((basic_id, _basic_secret)), Some(body_id)) if basic_id != *body_id => {
            return oauth_json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Conflicting client_id in Authorization header and request body",
            );
        }
        (Some((basic_id, basic_secret)), _) => (Some(basic_id), Some(basic_secret)),
        (None, body_id) => (body_id.clone(), parsed_body.client_secret.clone()),
    };

    match parsed_body.grant_type.as_deref() {
        Some("authorization_code") => {
            let Some(code) = parsed_body.code.as_deref().filter(|s| !s.is_empty()) else {
                return oauth_json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Missing code parameter",
                );
            };
            let Some(code_verifier) = parsed_body
                .code_verifier
                .as_deref()
                .filter(|s| !s.is_empty())
            else {
                return oauth_json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Missing PKCE code_verifier parameter",
                );
            };

            let claims = match verify_compact::<AuthCodeClaims>(
                PREFIX_AUTH_CODE,
                &engine.auth_code_key,
                code,
            ) {
                Ok(c) if now_unix_secs() < c.exp => c,
                _ => {
                    return oauth_json_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "Authorization code is invalid or expired",
                    );
                }
            };

            if let Err((err_code, err_desc)) = engine.authenticate_token_client(
                &claims.cid,
                effective_client_id.as_deref(),
                effective_client_secret.as_deref(),
            ) {
                let status = if err_code == "invalid_client" {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::BAD_REQUEST
                };
                return oauth_json_error(status, err_code, err_desc);
            }

            if let Some(redirect_uri) = parsed_body.redirect_uri.as_deref()
                && redirect_uri != claims.ruri
            {
                return oauth_json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "redirect_uri does not match authorization request",
                );
            }

            if !engine.consume_auth_code_jti(&claims.jti, claims.exp) {
                return oauth_json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "Authorization code has already been used",
                );
            }

            let computed_challenge = compute_pkce_s256(code_verifier);
            if !constant_time_str_eq(&computed_challenge, &claims.cc) {
                return oauth_json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "Invalid PKCE code_verifier",
                );
            }

            match engine.issue_token_pair(&claims.cid, claims.scp, claims.res) {
                Ok(payload) => token_success_response(payload),
                Err(err) => {
                    oauth_json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", &err)
                }
            }
        }
        Some("refresh_token") => {
            let Some(refresh_tok) = parsed_body
                .refresh_token
                .as_deref()
                .filter(|s| !s.is_empty())
            else {
                return oauth_json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Missing refresh_token parameter",
                );
            };

            let claims = match verify_compact::<TokenClaims>(
                PREFIX_REFRESH_TOKEN,
                &engine.refresh_token_key,
                refresh_tok,
            ) {
                Ok(c) if now_unix_secs() < c.exp => c,
                _ => {
                    return oauth_json_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "Refresh token is invalid or expired",
                    );
                }
            };

            if let Err((err_code, err_desc)) = engine.authenticate_token_client(
                &claims.cid,
                effective_client_id.as_deref(),
                effective_client_secret.as_deref(),
            ) {
                let status = if err_code == "invalid_client" {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::BAD_REQUEST
                };
                return oauth_json_error(status, err_code, err_desc);
            }

            match engine.issue_token_pair(&claims.cid, claims.scp, claims.res) {
                Ok(payload) => token_success_response(payload),
                Err(err) => {
                    oauth_json_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", &err)
                }
            }
        }
        _ => oauth_json_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Only authorization_code and refresh_token grant types are supported",
        ),
    }
}

fn derive_subkey(master: &hmac::Key, label: &[u8]) -> hmac::Key {
    let tag = hmac::sign(master, label);
    hmac::Key::new(hmac::HMAC_SHA256, tag.as_ref())
}

fn sign_compact<T: Serialize>(prefix: &str, key: &hmac::Key, claims: &T) -> Result<String, String> {
    let json =
        serde_json::to_vec(claims).map_err(|e| format!("Failed to serialize OAuth claims: {e}"))?;
    let payload = URL_SAFE_NO_PAD.encode(json);
    let sig = hmac::sign(key, payload.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
    Ok(format!("{prefix}.{payload}.{sig_b64}"))
}

fn verify_compact<T: DeserializeOwned>(
    expected_prefix: &str,
    key: &hmac::Key,
    token: &str,
) -> Result<T, String> {
    let mut parts = token.split('.');
    let Some(prefix) = parts.next() else {
        return Err("Empty token".to_string());
    };
    let Some(payload) = parts.next() else {
        return Err("Missing token payload".to_string());
    };
    let Some(sig_b64) = parts.next() else {
        return Err("Missing token signature".to_string());
    };
    if parts.next().is_some() || prefix != expected_prefix {
        return Err("Invalid token format or prefix".to_string());
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| "Invalid signature encoding".to_string())?;
    hmac::verify(key, payload.as_bytes(), &sig_bytes)
        .map_err(|_| "Signature verification failed".to_string())?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| "Invalid payload encoding".to_string())?;
    serde_json::from_slice::<T>(&payload_bytes).map_err(|e| format!("Invalid claims JSON: {e}"))
}

pub fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let a_digest = digest::digest(&digest::SHA256, a.as_bytes());
    let b_digest = digest::digest(&digest::SHA256, b.as_bytes());
    let mut diff = 0u8;
    for (&x, &y) in a_digest.as_ref().iter().zip(b_digest.as_ref().iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn compute_pkce_s256(verifier: &str) -> String {
    let hash = digest::digest(&digest::SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash.as_ref())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn header_first_token(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn is_safe_host_header(host: &str) -> bool {
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

fn is_loopback_host(host: &str) -> bool {
    let without_port = host.split(':').next().unwrap_or(host);
    matches!(
        without_port.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    )
}

fn is_valid_dcr_redirect_uri(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.fragment().is_some() {
        return false;
    }
    match parsed.scheme() {
        "https" => parsed.host_str().is_some(),
        "http" => parsed.host_str().is_some_and(is_loopback_host),
        _ => false,
    }
}

fn validate_resource_param(raw: &str, expected_origin: &str) -> Result<String, &'static str> {
    let parsed = Url::parse(raw).map_err(|_| "Invalid resource URI")?;
    let expected = Url::parse(expected_origin).map_err(|_| "Invalid server origin")?;
    if parsed.scheme() != expected.scheme()
        || parsed.host_str() != expected.host_str()
        || parsed.port_or_known_default() != expected.port_or_known_default()
    {
        return Err("resource parameter does not match this MCP server origin");
    }
    Ok(raw.to_string())
}

fn parse_form_params(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn parse_token_body(headers: &HeaderMap, body: &[u8]) -> Result<TokenBody, String> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

    if is_json {
        serde_json::from_slice::<TokenBody>(body)
            .map_err(|e| format!("Invalid JSON token request body: {e}"))
    } else {
        let map = parse_form_params(body);
        Ok(TokenBody {
            grant_type: map.get("grant_type").cloned(),
            code: map.get("code").cloned(),
            redirect_uri: map.get("redirect_uri").cloned(),
            client_id: map.get("client_id").cloned(),
            client_secret: map.get("client_secret").cloned(),
            code_verifier: map.get("code_verifier").cloned(),
            refresh_token: map.get("refresh_token").cloned(),
        })
    }
}

fn extract_basic_auth(headers: &HeaderMap) -> Result<Option<(String, String)>, &'static str> {
    let Some(raw) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Ok(None);
    };

    let Some(b64) = raw
        .strip_prefix("Basic ")
        .or_else(|| raw.strip_prefix("basic "))
    else {
        return Ok(None);
    };

    let decoded = BASE64_STANDARD
        .decode(b64.trim())
        .map_err(|_| "Invalid Basic Authorization header encoding")?;
    let decoded_str =
        String::from_utf8(decoded).map_err(|_| "Invalid UTF-8 in Basic Authorization header")?;
    let Some((raw_id, raw_secret)) = decoded_str.split_once(':') else {
        return Err("Malformed Basic Authorization credentials");
    };

    let client_id = percent_decode_form(raw_id);
    let client_secret = percent_decode_form(raw_secret);
    Ok(Some((client_id, client_secret)))
}

fn percent_decode_form(raw: &str) -> String {
    url::form_urlencoded::parse(format!("v={raw}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| raw.to_string())
}

fn oauth_json_error(status: StatusCode, error: &str, description: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "error": error,
            "error_description": description,
        })),
    )
        .into_response()
}

fn token_success_response(payload: serde_json::Value) -> Response {
    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(payload),
    )
        .into_response()
}

fn redirect_location_response(location: &str) -> Response {
    let mut resp = (
        StatusCode::FOUND,
        [(header::CACHE_CONTROL, "no-store")],
        "Redirecting...",
    )
        .into_response();
    if let Ok(hv) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, hv);
    }
    resp
}

fn redirect_oauth_error(
    redirect_uri: &str,
    state: Option<&str>,
    error: &str,
    description: &str,
) -> Response {
    let Ok(mut target) = Url::parse(redirect_uri) else {
        return authorize_error_page(StatusCode::BAD_REQUEST, description);
    };
    {
        let mut qp = target.query_pairs_mut();
        qp.append_pair("error", error);
        qp.append_pair("error_description", description);
        if let Some(st) = state {
            qp.append_pair("state", st);
        }
    }
    redirect_location_response(target.as_str())
}

fn render_consent_page(
    status: StatusCode,
    claims: &AuthRequestClaims,
    req_token: &str,
    error_message: Option<&str>,
) -> Response {
    let client_label = claims
        .cname
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("MCP Client");
    let scope_label = claims.scp.as_deref().unwrap_or("mcp:access");
    let redirect_host = Url::parse(&claims.ruri)
        .ok()
        .and_then(|u| u.host_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| claims.ruri.clone());

    let error_banner = match error_message {
        Some(msg) => format!(
            r#"<div class="err" role="alert">{}</div>"#,
            escape_html(msg)
        ),
        None => String::new(),
    };

    let html = format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>授权接入 MyMesh MCP</title>
  <style>
    :root {{
      color-scheme: light dark;
      --bg: #f6f7fb;
      --card: #ffffff;
      --text: #111827;
      --muted: #6b7280;
      --border: #e5e7eb;
      --accent: #2563eb;
      --accent-hover: #1d4ed8;
      --err-bg: #fef2f2;
      --err-text: #b91c1c;
    }}
    @media (prefers-color-scheme: dark) {{
      :root {{
        --bg: #0f172a;
        --card: #1e293b;
        --text: #f1f5f9;
        --muted: #94a3b8;
        --border: #334155;
        --accent: #3b82f6;
        --accent-hover: #2563eb;
        --err-bg: #450a0a;
        --err-text: #fca5a5;
      }}
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0; min-height: 100vh; display: flex; align-items: center; justify-content: center;
      padding: 20px; background: var(--bg); color: var(--text);
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    }}
    .card {{
      width: 100%; max-width: 420px; background: var(--card); border: 1px solid var(--border);
      border-radius: 16px; padding: 28px; box-shadow: 0 12px 30px rgba(0, 0, 0, 0.08);
    }}
    .badge {{
      display: inline-block; font-size: 12px; font-weight: 600; color: var(--accent);
      background: rgba(37, 99, 235, 0.12); padding: 4px 10px; border-radius: 999px;
    }}
    h1 {{ font-size: 20px; margin: 12px 0 6px; }}
    p.sub {{ margin: 0 0 18px; font-size: 14px; color: var(--muted); line-height: 1.5; }}
    .meta {{
      font-size: 13px; border: 1px solid var(--border); border-radius: 10px;
      padding: 12px 14px; margin-bottom: 18px; line-height: 1.7;
    }}
    .meta div {{ display: flex; justify-content: space-between; gap: 12px; }}
    .meta span {{ color: var(--muted); }}
    .err {{
      background: var(--err-bg); color: var(--err-text); font-size: 13px;
      padding: 10px 12px; border-radius: 8px; margin-bottom: 14px;
    }}
    label {{ display: block; font-size: 13px; font-weight: 600; margin-bottom: 6px; }}
    input[type="password"] {{
      width: 100%; padding: 11px 12px; border-radius: 10px; border: 1px solid var(--border);
      background: transparent; color: var(--text); font-size: 15px; margin-bottom: 16px;
    }}
    .actions {{ display: flex; gap: 10px; }}
    button {{
      flex: 1; padding: 11px 14px; border-radius: 10px; font-size: 14px; font-weight: 600;
      cursor: pointer; border: 1px solid var(--border);
    }}
    .btn-primary {{ background: var(--accent); color: #fff; border-color: var(--accent); }}
    .btn-primary:hover {{ background: var(--accent-hover); }}
    .btn-cancel {{ background: transparent; color: var(--text); }}
  </style>
</head>
<body>
  <main class="card">
    <span class="badge">MyMesh OAuth 2.1</span>
    <h1>授权连接到个人服务网格</h1>
    <p class="sub"><strong>{client}</strong> 请求访问你的 MyMesh MCP 工具与个人服务。</p>
    <div class="meta">
      <div><span>回调域名</span><strong>{redirect}</strong></div>
      <div><span>请求权限</span><strong>{scope}</strong></div>
    </div>
    {error_banner}
    <form method="POST" action="/oauth/authorize">
      <input type="hidden" name="req_token" value="{req_token}" />
      <label for="password">MyMesh 管理口令</label>
      <input id="password" name="password" type="password" autocomplete="current-password" placeholder="输入 MYMESH_OAUTH_PASSWORD 或 MYMESH_AUTH_TOKEN" autofocus />
      <div class="actions">
        <button class="btn-cancel" type="submit" name="decision" value="deny">拒绝</button>
        <button class="btn-primary" type="submit" name="decision" value="allow">确认授权</button>
      </div>
    </form>
  </main>
</body>
</html>"#,
        client = escape_html(client_label),
        redirect = escape_html(&redirect_host),
        scope = escape_html(scope_label),
        error_banner = error_banner,
        req_token = escape_html(req_token),
    );

    // Note: Intentionally omit `Content-Security-Policy: form-action 'self'` so browsers
    // allow the 302 redirect back to `https://oauth-redirect.googleusercontent.com/...`.
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(html),
    )
        .into_response()
}

fn authorize_error_page(status: StatusCode, message: &str) -> Response {
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>MyMesh OAuth 请求错误</title>
  <style>
    body {{
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
      display: flex; align-items: center; justify-content: center; min-height: 100vh;
      margin: 0; padding: 20px; background: #f6f7fb; color: #111827;
    }}
    .card {{
      max-width: 420px; width: 100%; background: #fff; border: 1px solid #e5e7eb;
      border-radius: 14px; padding: 24px;
    }}
    h1 {{ font-size: 18px; margin: 0 0 8px; color: #b91c1c; }}
    p {{ margin: 0; font-size: 14px; color: #4b5563; line-height: 1.5; }}
  </style>
</head>
<body>
  <main class="card">
    <h1>无法完成授权请求</h1>
    <p>{}</p>
  </main>
</body>
</html>"#,
        escape_html(message)
    );
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Html(html),
    )
        .into_response()
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sign_verify_and_prefix_isolation() {
        let cfg = OAuthConfig {
            enabled: true,
            public_url: None,
            password: Some("my-secret-pass".to_string()),
            signing_secret: Some("my-signing-secret".to_string()),
            client_id: "mymesh-gemini".to_string(),
            client_secret: None,
            access_token_ttl_secs: 3600,
            refresh_token_ttl_secs: 86400,
            allowed_redirect_uris: vec![],
        };
        let engine = OAuthEngine::new(cfg).unwrap();

        let token_pair = engine
            .issue_token_pair("mymesh-gemini", Some("mcp:access".to_string()), None)
            .unwrap();
        let access = token_pair["access_token"].as_str().unwrap();
        let refresh = token_pair["refresh_token"].as_str().unwrap();

        assert!(access.starts_with("mma."));
        assert!(refresh.starts_with("mmr."));
        assert!(engine.verify_access_token(access));
        // Refresh token must never pass access token verification
        assert!(!engine.verify_access_token(refresh));
    }

    #[test]
    fn test_redirect_uri_and_origin_resolution() {
        let cfg = OAuthConfig {
            enabled: true,
            public_url: None,
            password: Some("pw".to_string()),
            signing_secret: Some("sec".to_string()),
            client_id: "mymesh-gemini".to_string(),
            client_secret: None,
            access_token_ttl_secs: 3600,
            refresh_token_ttl_secs: 86400,
            allowed_redirect_uris: vec!["https://partner.example.com/oauth/cb".to_string()],
        };
        let engine = OAuthEngine::new(cfg).unwrap();

        assert!(engine.is_trusted_static_redirect_uri(
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-123"
        ));
        assert!(engine.is_trusted_static_redirect_uri("http://127.0.0.1:4321/callback"));
        assert!(engine.is_trusted_static_redirect_uri("https://partner.example.com/oauth/cb"));
        assert!(!engine.is_trusted_static_redirect_uri("https://evil.example.com/cb"));
        assert!(!engine.is_trusted_static_redirect_uri("http://evil.example.com/cb"));
        assert!(!is_valid_dcr_redirect_uri(
            "https://oauth-redirect.googleusercontent.com/r/1#frag"
        ));

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static("mymesh-mcp-123.us-west1.run.app"),
        );
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(
            engine.resolve_public_origin(&headers),
            "https://mymesh-mcp-123.us-west1.run.app"
        );
    }
}
