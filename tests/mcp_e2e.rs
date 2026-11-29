use axum::{
    Router,
    body::Bytes,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use chrono_tz::Asia::Shanghai;
use mymesh_mcp::{
    build_http_router,
    config::{BarkConfig, ICloudConfig, MeshConfig, OAuthConfig},
    install_crypto_provider,
};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    object,
    transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    },
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default)]
struct MockCalDavState {
    saved_events: Arc<Mutex<HashMap<String, String>>>,
}

fn check_basic_auth(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.starts_with("Basic "))
}

async fn mock_caldav_handler(State(state): State<MockCalDavState>, req: Request) -> Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let headers = req.headers().clone();

    if !check_basic_auth(&headers) {
        return (StatusCode::UNAUTHORIZED, "Missing Basic Auth").into_response();
    }

    let _body_bytes: Bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();

    match (method.as_str(), path.as_str()) {
        ("PROPFIND", "/") => (
            StatusCode::MOVED_PERMANENTLY,
            [(header::LOCATION, "/pod01/")],
            "",
        )
            .into_response(),

        ("PROPFIND", "/pod01/") => {
            let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/pod01/</d:href>
    <d:propstat>
      <d:prop>
        <d:current-user-principal>
          <d:href>/123456/principal/</d:href>
        </d:current-user-principal>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
            (
                StatusCode::MULTI_STATUS,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                xml,
            )
                .into_response()
        }

        ("PROPFIND", "/123456/principal/") => {
            let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/123456/principal/</d:href>
    <d:propstat>
      <d:prop>
        <c:calendar-home-set>
          <d:href>/123456/calendars/</d:href>
        </c:calendar-home-set>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
            (
                StatusCode::MULTI_STATUS,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                xml,
            )
                .into_response()
        }

        ("PROPFIND", "/123456/calendars/") => {
            let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:ical="http://apple.com/ns/ical/">
  <d:response>
    <d:href>/123456/calendars/inbox/</d:href>
    <d:propstat>
      <d:prop>
        <d:displayname>Inbox</d:displayname>
        <d:resourcetype><d:collection/><c:calendar/><c:schedule-inbox/></d:resourcetype>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/123456/calendars/reminders/</d:href>
    <d:propstat>
      <d:prop>
        <d:displayname>提醒事项</d:displayname>
        <d:resourcetype><d:collection/><c:calendar/></d:resourcetype>
        <c:supported-calendar-component-set>
          <c:comp name="VTODO"/>
        </c:supported-calendar-component-set>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/123456/calendars/personal/</d:href>
    <d:propstat>
      <d:prop>
        <d:displayname>个人</d:displayname>
        <d:resourcetype><d:collection/><c:calendar/></d:resourcetype>
        <c:supported-calendar-component-set>
          <c:comp name="VEVENT"/>
        </c:supported-calendar-component-set>
        <ical:calendar-color>#007AFF</ical:calendar-color>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
  <d:response>
    <d:href>/123456/calendars/family-uuid/</d:href>
    <d:propstat>
      <d:prop>
        <d:displayname>家庭</d:displayname>
        <d:resourcetype><d:collection/><c:calendar/></d:resourcetype>
        <c:supported-calendar-component-set>
          <c:comp name="VEVENT"/>
        </c:supported-calendar-component-set>
        <ical:calendar-color>#FF2D55</ical:calendar-color>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
            (
                StatusCode::MULTI_STATUS,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                xml,
            )
                .into_response()
        }

        ("REPORT", "/123456/calendars/family-uuid/") => {
            let events = state.saved_events.lock().unwrap();
            let mut responses = String::new();
            for (filename, ics) in events.iter() {
                let escaped_ics = ics
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                responses.push_str(&format!(
                    r#"<d:response>
    <d:href>/123456/calendars/family-uuid/{filename}</d:href>
    <d:propstat>
      <d:prop>
        <d:getetag>"etag-1"</d:getetag>
        <c:calendar-data>{escaped_ics}</c:calendar-data>
      </d:prop>
      <d:status>HTTP/1.1 200 OK</d:status>
    </d:propstat>
  </d:response>"#
                ));
            }
            let xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  {responses}
</d:multistatus>"#
            );
            (
                StatusCode::MULTI_STATUS,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                xml,
            )
                .into_response()
        }

        _ => (StatusCode::NOT_FOUND, "Not Found").into_response(),
    }
}

async fn mock_put_event(
    State(state): State<MockCalDavState>,
    Path(filename): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !check_basic_auth(&headers) {
        return (StatusCode::UNAUTHORIZED, "Missing Basic Auth").into_response();
    }
    state.saved_events.lock().unwrap().insert(filename, body);
    StatusCode::CREATED.into_response()
}

#[tokio::test]
async fn test_unconfigured_providers_only_expose_mymesh_status() {
    install_crypto_provider();

    let config = Arc::new(MeshConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        default_timezone: Shanghai,
        auth_token: None,
        allowed_hosts: vec![],
        stateful_sessions: false,
        oauth: OAuthConfig::default(),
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

    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp")),
    );
    let client = ().serve(transport).await.unwrap();

    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, vec!["mymesh_status"]);

    let status_res = client
        .call_tool(CallToolRequestParams::new("mymesh_status"))
        .await
        .unwrap();
    let status_text = serde_json::to_string(&status_res.content).unwrap();
    assert!(status_text.contains("MyMesh"));
    assert!(status_text.contains(r#"\"enabled\": false"#));

    client.cancel().await.ok();
    ct.cancel();
}

#[tokio::test]
async fn test_end_to_end_mymesh_icloud_flow() {
    install_crypto_provider();

    let caldav_state = MockCalDavState::default();
    let caldav_router = Router::new()
        .route(
            "/123456/calendars/family-uuid/{filename}",
            axum::routing::put(mock_put_event),
        )
        .fallback(any(mock_caldav_handler))
        .with_state(caldav_state.clone());

    let caldav_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let caldav_addr = caldav_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(caldav_listener, caldav_router).await.unwrap();
    });

    let config = Arc::new(MeshConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        default_timezone: Shanghai,
        auth_token: Some("mymesh-cloud-run-token".to_string()),
        allowed_hosts: vec![],
        stateful_sessions: false,
        oauth: OAuthConfig::default(),
        icloud: ICloudConfig {
            caldav_url: format!("http://127.0.0.1:{}/", caldav_addr.port()),
            username: Some("yangzhuoluo@icloud.com".to_string()),
            password: Some("test-app-password".to_string()),
            family_calendar: None,
        },
        bark: BarkConfig::default(),
        remotes: vec![],
    });

    let ct = CancellationToken::new();
    let mcp_app = build_http_router(config, ct.child_token()).unwrap();
    let mcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_addr = mcp_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mcp_listener, mcp_app).await.unwrap();
    });

    let base_http = format!("http://{mcp_addr}");
    let http_client = reqwest::Client::builder().no_proxy().build().unwrap();

    let health_resp = http_client
        .get(format!("{base_http}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json: serde_json::Value = health_resp.json().await.unwrap();
    assert_eq!(health_json["service"], "mymesh-mcp");
    assert_eq!(health_json["brand"], "MyMesh");
    assert_eq!(
        health_json["enabled_services"],
        serde_json::json!(["icloud"])
    );

    let unauth_resp = http_client
        .post(format!("{base_http}/mcp"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

    let transport = StreamableHttpClientTransport::with_client(
        http_client,
        StreamableHttpClientTransportConfig::with_uri(format!("{base_http}/mcp"))
            .auth_header("mymesh-cloud-run-token"),
    );

    let mcp_client = ().serve(transport).await.expect("MCP client connect");

    let tools = mcp_client.list_all_tools().await.expect("list_all_tools");
    let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(tool_names.contains(&"mymesh_status"));
    assert!(tool_names.contains(&"icloud_add_family_event"));
    assert!(tool_names.contains(&"icloud_list_calendars"));
    assert!(tool_names.contains(&"icloud_add_calendar_event"));
    assert!(tool_names.contains(&"icloud_list_calendar_events"));

    let list_cal_res = mcp_client
        .call_tool(CallToolRequestParams::new("icloud_list_calendars"))
        .await
        .expect("call icloud_list_calendars");
    assert_ne!(list_cal_res.is_error, Some(true));
    let list_cal_text = serde_json::to_string(&list_cal_res.content).unwrap();
    assert!(list_cal_text.contains("家庭"));
    assert!(list_cal_text.contains("个人"));
    assert!(!list_cal_text.contains("提醒事项"));

    let add_res = mcp_client
        .call_tool(
            CallToolRequestParams::new("icloud_add_family_event").with_arguments(object!({
                "summary": "家庭聚餐 (MyMesh 测试)",
                "start_time": "2026-11-28 18:00",
                "description": "通过 MyMesh 个人互联网服务网格添加的日历事件",
                "location": "家里"
            })),
        )
        .await
        .expect("call icloud_add_family_event");
    assert_ne!(
        add_res.is_error,
        Some(true),
        "unexpected error: {add_res:?}"
    );

    {
        let stored = caldav_state.saved_events.lock().unwrap();
        assert_eq!(stored.len(), 1);
        let ics = stored.values().next().unwrap();
        assert!(ics.contains("DTSTART:20261128T100000Z"), "ics was:\n{ics}");
        assert!(ics.contains("DTEND:20261128T110000Z"), "ics was:\n{ics}");
        assert!(
            ics.contains("SUMMARY:家庭聚餐 (MyMesh 测试)"),
            "ics was:\n{ics}"
        );
        assert!(ics.contains("LOCATION:家里"), "ics was:\n{ics}");
    }

    let query_res = mcp_client
        .call_tool(
            CallToolRequestParams::new("icloud_list_calendar_events").with_arguments(object!({
                "start_time": "2026-11-28 00:00",
                "days": 2
            })),
        )
        .await
        .expect("call icloud_list_calendar_events");
    assert_ne!(query_res.is_error, Some(true));
    let query_text = serde_json::to_string(&query_res.content).unwrap();
    assert!(
        query_text.contains("家庭聚餐 (MyMesh 测试)"),
        "query_text: {query_text}"
    );

    mcp_client.cancel().await.ok();
    ct.cancel();
}

#[derive(Clone, Default)]
struct MockBarkState {
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
}

async fn mock_bark_push_handler(
    State(state): State<MockBarkState>,
    axum::Json(payload): axum::Json<serde_json::Value>,
) -> Response {
    state.requests.lock().unwrap().push(payload);
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({
            "code": 200,
            "message": "success",
            "timestamp": 1764345600
        })),
    )
        .into_response()
}

#[tokio::test]
async fn test_end_to_end_mymesh_bark_iphone_push_flow() {
    use std::collections::BTreeMap;

    install_crypto_provider();

    let bark_state = MockBarkState::default();
    let bark_router = Router::new()
        .route("/push", axum::routing::post(mock_bark_push_handler))
        .with_state(bark_state.clone());

    let bark_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bark_addr = bark_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(bark_listener, bark_router).await.unwrap();
    });

    let mut devices = BTreeMap::new();
    devices.insert("ipad".to_string(), "TestKeyIPad987654321".to_string());

    let config = Arc::new(MeshConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        default_timezone: Shanghai,
        auth_token: Some("mymesh-bark-token".to_string()),
        allowed_hosts: vec![],
        stateful_sessions: false,
        oauth: OAuthConfig::default(),
        icloud: ICloudConfig::default(),
        bark: BarkConfig {
            server_url: format!("http://127.0.0.1:{}", bark_addr.port()),
            device_key: Some("TestKeyPrimary123456".to_string()),
            default_title: Some("MyMesh".to_string()),
            default_group: Some("MyMesh".to_string()),
            devices,
        },
        remotes: vec![],
    });

    let ct = CancellationToken::new();
    let mcp_app = build_http_router(config, ct.child_token()).unwrap();
    let mcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_addr = mcp_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mcp_listener, mcp_app).await.unwrap();
    });

    let base_http = format!("http://{mcp_addr}");
    let http_client = reqwest::Client::builder().no_proxy().build().unwrap();

    let health_resp = http_client
        .get(format!("{base_http}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json: serde_json::Value = health_resp.json().await.unwrap();
    assert_eq!(health_json["enabled_services"], serde_json::json!(["bark"]));

    let transport = StreamableHttpClientTransport::with_client(
        http_client,
        StreamableHttpClientTransportConfig::with_uri(format!("{base_http}/mcp"))
            .auth_header("mymesh-bark-token"),
    );
    let mcp_client = ().serve(transport).await.expect("MCP client connect");

    let tools = mcp_client.list_all_tools().await.expect("list_all_tools");
    let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(tool_names.contains(&"mymesh_status"));
    assert!(tool_names.contains(&"bark_push_message"));
    assert!(!tool_names.contains(&"icloud_list_calendars"));

    let status_res = mcp_client
        .call_tool(CallToolRequestParams::new("mymesh_status"))
        .await
        .expect("call mymesh_status");
    let status_text = serde_json::to_string(&status_res.content).unwrap();
    assert!(status_text.contains("bark_push_message"));

    let push_res = mcp_client
        .call_tool(
            CallToolRequestParams::new("bark_push_message").with_arguments(object!({
                "title": "验证码提醒",
                "subtitle": "安全登录",
                "body": "您的验证码是 123456",
                "level": "timeSensitive",
                "url": "https://example.com/ok",
                "copy": "123456",
                "auto_copy": true,
                "badge": 3,
                "call": true,
                "volume": 12,
                "is_archive": true
            })),
        )
        .await
        .expect("call bark_push_message");
    assert_ne!(
        push_res.is_error,
        Some(true),
        "unexpected error: {push_res:?}"
    );
    let push_text = serde_json::to_string(&push_res.content).unwrap();
    assert!(
        !push_text.contains("TestKeyPrimary123456"),
        "raw device_key leaked in receipt: {push_text}"
    );
    assert!(push_text.contains("Test...3456"));

    {
        let recorded = bark_state.requests.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let p = &recorded[0];
        assert_eq!(p["device_key"], "TestKeyPrimary123456");
        assert!(p.get("device_keys").is_none());
        assert_eq!(p["title"], "验证码提醒");
        assert_eq!(p["subtitle"], "安全登录");
        assert_eq!(p["body"], "您的验证码是 123456");
        assert_eq!(p["level"], "timeSensitive");
        assert_eq!(p["group"], "MyMesh");
        assert_eq!(p["url"], "https://example.com/ok");
        assert_eq!(p["copy"], "123456");
        assert_eq!(p["autoCopy"], "1");
        assert_eq!(p["badge"], 3);
        assert_eq!(p["call"], "1");
        assert_eq!(p["volume"], 10);
        assert_eq!(p["isArchive"], "1");
    }

    let broadcast_res = mcp_client
        .call_tool(
            CallToolRequestParams::new("bark_push_message").with_arguments(object!({
                "body": "全设备通知测试",
                "device": "all"
            })),
        )
        .await
        .expect("call bark_push_message broadcast");
    assert_ne!(broadcast_res.is_error, Some(true));

    {
        let recorded = bark_state.requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let p = &recorded[1];
        assert!(p.get("device_key").is_none());
        assert_eq!(
            p["device_keys"],
            serde_json::json!(["TestKeyPrimary123456", "TestKeyIPad987654321"])
        );
        assert_eq!(p["title"], "MyMesh");
        assert_eq!(p["group"], "MyMesh");
    }

    let empty_err = mcp_client
        .call_tool(
            CallToolRequestParams::new("bark_push_message")
                .with_arguments(object!({ "body": "   " })),
        )
        .await
        .expect("call bark_push_message empty body");
    assert_eq!(empty_err.is_error, Some(true));

    mcp_client.cancel().await.ok();
    ct.cancel();
}
