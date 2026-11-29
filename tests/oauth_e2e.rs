use axum::http::{StatusCode, header};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono_tz::Asia::Shanghai;
use mymesh_mcp::{
    build_http_router,
    config::{BarkConfig, ICloudConfig, MeshConfig, OAuthConfig},
    install_crypto_provider,
};
use ring::digest;
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    },
};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use url::Url;

fn pkce_s256(verifier: &str) -> String {
    let hash = digest::digest(&digest::SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash.as_ref())
}

fn build_query_url(base: &str, params: &[(&str, &str)]) -> String {
    Url::parse_with_params(base, params).unwrap().to_string()
}

fn encode_form(params: &[(&str, &str)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in params {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn extract_req_token(html: &str) -> String {
    let marker = r#"name="req_token" value=""#;
    let start = html
        .find(marker)
        .expect("missing req_token hidden input in consent HTML")
        + marker.len();
    let end = html[start..]
        .find('"')
        .expect("unterminated req_token value attribute");
    html[start..start + end].to_string()
}

#[tokio::test]
async fn test_gemini_web_oauth_21_end_to_end_and_dual_mode_auth() {
    install_crypto_provider();

    let static_token = "mymesh-static-api-token";
    let web_password = "mymesh-gemini-web-password";

    let config = Arc::new(MeshConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        default_timezone: Shanghai,
        auth_token: Some(static_token.to_string()),
        allowed_hosts: vec![],
        stateful_sessions: false,
        oauth: OAuthConfig {
            enabled: true,
            public_url: None,
            password: Some(web_password.to_string()),
            signing_secret: Some("unit-test-hmac-master-secret".to_string()),
            client_id: "mymesh-gemini".to_string(),
            client_secret: None,
            access_token_ttl_secs: 3600,
            refresh_token_ttl_secs: 86400,
            allowed_redirect_uris: vec![],
        },
        icloud: ICloudConfig::default(),
        bark: BarkConfig::default(),
        remotes: vec![],
    });

    let ct = CancellationToken::new();
    let app = build_http_router(config, ct.child_token()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let base_url = format!("http://{addr}");
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 0. Health check exposes oauth_enabled=true
    let health_resp = http.get(format!("{base_url}/health")).send().await.unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json: serde_json::Value = health_resp.json().await.unwrap();
    assert_eq!(health_json["oauth_enabled"], true);

    // 1. Unauthenticated /mcp request returns 401 with RFC 9728 resource_metadata
    let unauth_resp = http
        .post(format!("{base_url}/mcp"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);
    let www_auth = unauth_resp
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .unwrap()
        .to_str()
        .unwrap();
    let expected_meta_url = format!("{base_url}/.well-known/oauth-protected-resource/mcp");
    assert!(
        www_auth.contains(&format!(r#"resource_metadata="{expected_meta_url}""#)),
        "unexpected WWW-Authenticate header: {www_auth}"
    );

    // 2. Protected resource metadata (both /mcp suffix and root)
    for path in [
        "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-protected-resource",
    ] {
        let resp = http.get(format!("{base_url}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(json["resource"], format!("{base_url}/mcp"));
        assert_eq!(json["authorization_servers"], serde_json::json!([base_url]));
    }

    // 3. Authorization server metadata (RFC 8414 & OIDC discovery)
    for path in [
        "/.well-known/oauth-authorization-server",
        "/.well-known/openid-configuration",
    ] {
        let resp = http.get(format!("{base_url}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(json["issuer"], base_url);
        assert_eq!(
            json["code_challenge_methods_supported"],
            serde_json::json!(["S256"])
        );
        let auth_methods = json["token_endpoint_auth_methods_supported"]
            .as_array()
            .unwrap();
        assert!(auth_methods.iter().any(|m| m == "none"));
        assert_eq!(
            json["registration_endpoint"],
            format!("{base_url}/oauth/register")
        );
    }

    // 4. Dynamic Client Registration (reject insecure redirect_uri, accept Google relay)
    let bad_dcr = http
        .post(format!("{base_url}/oauth/register"))
        .json(&serde_json::json!({
            "client_name": "Evil Client",
            "redirect_uris": ["http://evil.example.com/callback"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_dcr.status(), StatusCode::BAD_REQUEST);

    let google_redirect =
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-123";
    let dcr_resp = http
        .post(format!("{base_url}/oauth/register"))
        .json(&serde_json::json!({
            "client_name": "Google Gemini",
            "redirect_uris": [google_redirect],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dcr_resp.status(), StatusCode::CREATED);
    let dcr_json: serde_json::Value = dcr_resp.json().await.unwrap();
    let client_id = dcr_json["client_id"].as_str().unwrap().to_string();
    assert!(client_id.starts_with("dcr."));
    assert!(dcr_json.get("client_secret").is_none());

    // 5. GET /oauth/authorize -> consent HTML (no restrictive form-action CSP)
    let verifier_1 = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk-verifier-one";
    let challenge_1 = pkce_s256(verifier_1);
    let auth_get_url = build_query_url(
        &format!("{base_url}/oauth/authorize"),
        &[
            ("response_type", "code"),
            ("client_id", client_id.as_str()),
            ("redirect_uri", google_redirect),
            ("code_challenge", challenge_1.as_str()),
            ("code_challenge_method", "S256"),
            ("state", "xyz-state"),
            ("scope", "mcp:access offline_access"),
        ],
    );
    let auth_get = http.get(auth_get_url).send().await.unwrap();
    assert_eq!(auth_get.status(), StatusCode::OK);
    if let Some(csp) = auth_get.headers().get(header::CONTENT_SECURITY_POLICY) {
        let csp_str = csp.to_str().unwrap();
        assert!(
            !csp_str.contains("form-action"),
            "CSP form-action would break Google OAuth redirect: {csp_str}"
        );
    }
    let consent_html = auth_get.text().await.unwrap();
    let req_token = extract_req_token(&consent_html);

    // Wrong password returns 401 and keeps user on consent form
    let wrong_pw_resp = http
        .post(format!("{base_url}/oauth/authorize"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encode_form(&[
            ("req_token", req_token.as_str()),
            ("password", "wrong-password"),
            ("decision", "allow"),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_pw_resp.status(), StatusCode::UNAUTHORIZED);

    // Correct password issues 302 redirect back to Google OAuth relay with code & state
    let ok_auth_resp = http
        .post(format!("{base_url}/oauth/authorize"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encode_form(&[
            ("req_token", req_token.as_str()),
            ("password", web_password),
            ("decision", "allow"),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_auth_resp.status(), StatusCode::FOUND);
    let loc_1 = ok_auth_resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    let parsed_loc_1 = Url::parse(loc_1).unwrap();
    assert_eq!(
        format!(
            "{}://{}{}",
            parsed_loc_1.scheme(),
            parsed_loc_1.host_str().unwrap(),
            parsed_loc_1.path()
        ),
        google_redirect
    );
    let code_1 = parsed_loc_1
        .query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    let state_1 = parsed_loc_1
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    assert!(code_1.starts_with("mmc."));
    assert_eq!(state_1, "xyz-state");

    // 6a. Wrong PKCE code_verifier must fail with 400 invalid_grant
    let bad_pkce_resp = http
        .post(format!("{base_url}/oauth/token"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encode_form(&[
            ("grant_type", "authorization_code"),
            ("code", code_1.as_str()),
            ("redirect_uri", google_redirect),
            ("client_id", client_id.as_str()),
            ("code_verifier", "completely-wrong-pkce-verifier"),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_pkce_resp.status(), StatusCode::BAD_REQUEST);
    let bad_pkce_json: serde_json::Value = bad_pkce_resp.json().await.unwrap();
    assert_eq!(bad_pkce_json["error"], "invalid_grant");

    // 6b. Issue fresh code_2, exchange with matching PKCE verifier, and verify replay rejection
    let verifier_2 = "second-valid-pkce-verifier-with-sufficient-entropy-0123456789";
    let challenge_2 = pkce_s256(verifier_2);
    let auth_get_2_url = build_query_url(
        &format!("{base_url}/oauth/authorize"),
        &[
            ("response_type", "code"),
            ("client_id", client_id.as_str()),
            ("redirect_uri", google_redirect),
            ("code_challenge", challenge_2.as_str()),
            ("code_challenge_method", "S256"),
            ("state", "state-two"),
            ("scope", "mcp:access offline_access"),
        ],
    );
    let auth_get_2 = http.get(auth_get_2_url).send().await.unwrap();
    let req_token_2 = extract_req_token(&auth_get_2.text().await.unwrap());
    let ok_auth_2 = http
        .post(format!("{base_url}/oauth/authorize"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encode_form(&[
            ("req_token", req_token_2.as_str()),
            ("password", web_password),
            ("decision", "allow"),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_auth_2.status(), StatusCode::FOUND);
    let loc_2 = Url::parse(
        ok_auth_2
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap();
    let code_2 = loc_2
        .query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .unwrap();

    let token_resp = http
        .post(format!("{base_url}/oauth/token"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encode_form(&[
            ("grant_type", "authorization_code"),
            ("code", code_2.as_str()),
            ("redirect_uri", google_redirect),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier_2),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(token_resp.status(), StatusCode::OK);
    let token_json: serde_json::Value = token_resp.json().await.unwrap();
    let access_token = token_json["access_token"].as_str().unwrap().to_string();
    let refresh_token = token_json["refresh_token"].as_str().unwrap().to_string();
    assert!(access_token.starts_with("mma."));
    assert!(refresh_token.starts_with("mmr."));
    assert_eq!(token_json["token_type"], "Bearer");
    assert_eq!(token_json["scope"], "mcp:access offline_access");

    // Replaying consumed code_2 must be rejected
    let replay_resp = http
        .post(format!("{base_url}/oauth/token"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encode_form(&[
            ("grant_type", "authorization_code"),
            ("code", code_2.as_str()),
            ("redirect_uri", google_redirect),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier_2),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_resp.status(), StatusCode::BAD_REQUEST);
    let replay_json: serde_json::Value = replay_resp.json().await.unwrap();
    assert_eq!(replay_json["error"], "invalid_grant");

    // 7. Connect official rmcp Streamable HTTP client using OAuth access_token
    let rmcp_http = reqwest::Client::builder().no_proxy().build().unwrap();
    let oauth_transport = StreamableHttpClientTransport::with_client(
        rmcp_http.clone(),
        StreamableHttpClientTransportConfig::with_uri(format!("{base_url}/mcp"))
            .auth_header(access_token),
    );
    let oauth_client = ().serve(oauth_transport).await.expect("connect with OAuth token");
    let tools = oauth_client.list_all_tools().await.unwrap();
    assert!(tools.iter().any(|t| t.name.as_ref() == "mymesh_status"));
    let status_res = oauth_client
        .call_tool(CallToolRequestParams::new("mymesh_status"))
        .await
        .unwrap();
    assert_ne!(status_res.is_error, Some(true));
    oauth_client.cancel().await.ok();

    // 8. Refresh token rotation yields a working access_token
    let refresh_resp = http
        .post(format!("{base_url}/oauth/token"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encode_form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", client_id.as_str()),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(refresh_resp.status(), StatusCode::OK);
    let rotated_json: serde_json::Value = refresh_resp.json().await.unwrap();
    let rotated_access = rotated_json["access_token"].as_str().unwrap().to_string();
    assert!(rotated_access.starts_with("mma."));
    let rotated_transport = StreamableHttpClientTransport::with_client(
        rmcp_http.clone(),
        StreamableHttpClientTransportConfig::with_uri(format!("{base_url}/mcp"))
            .auth_header(rotated_access),
    );
    let rotated_client =
        ().serve(rotated_transport)
            .await
            .expect("connect with refreshed OAuth token");
    assert!(!rotated_client.list_all_tools().await.unwrap().is_empty());
    rotated_client.cancel().await.ok();

    // 9. Static MYMESH_AUTH_TOKEN continues to work simultaneously (dual-mode)
    let static_transport = StreamableHttpClientTransport::with_client(
        rmcp_http,
        StreamableHttpClientTransportConfig::with_uri(format!("{base_url}/mcp"))
            .auth_header(static_token),
    );
    let static_client = ().serve(static_transport).await.expect("connect with static Bearer token");
    assert!(!static_client.list_all_tools().await.unwrap().is_empty());
    static_client.cancel().await.ok();

    ct.cancel();
}
