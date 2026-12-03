//! The status server against a fake source: its routes, access rules and a real socket. Nothing here
//! starts the engine or contacts Microsoft.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use sms_mcp::link::LinkState;
use sms_mcp::webstatus::{
    self, BearerToken, FakeStatusSource, LoginPrompt, StatusSnapshot, login_prompt_channel,
};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789";

fn connected() -> StatusSnapshot {
    StatusSnapshot {
        link: LinkState::Connected,
        phone_connected: true,
        signed_in: true,
        account: Some("j…@outlook.com".into()),
        selected_phone: Some("01234567".into()),
        last_sync_ms: Some(1_763_373_600_123),
        send_enabled: false,
        conversations: Some(12),
        unread: Some(3),
        uptime: Duration::from_secs(3_725),
    }
}

fn login_pending() -> StatusSnapshot {
    StatusSnapshot {
        link: LinkState::NeedsLogin,
        phone_connected: false,
        signed_in: false,
        account: None,
        selected_phone: None,
        last_sync_ms: None,
        conversations: None,
        unread: None,
        uptime: Duration::from_secs(42),
        ..connected()
    }
}

fn app(bind: &str, auth: Option<&str>, allowed_hosts: &[String]) -> Router {
    let (_tx, rx) = login_prompt_channel();
    webstatus::router(
        bind.parse().unwrap(),
        Arc::new(FakeStatusSource::new(connected())),
        rx,
        auth.map(BearerToken::new),
        allowed_hosts,
    )
}

fn get(path: &str, host: &str, auth: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().uri(path).header(header::HOST, host);
    if let Some(a) = auth {
        b = b.header(header::AUTHORIZATION, a);
    }
    b.body(Body::empty()).unwrap()
}

async fn text(r: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn routes_answer_with_the_right_types() {
    let app = app("127.0.0.1:8766", None, &[]);

    let r = app
        .clone()
        .oneshot(get("/healthz", "localhost:8766", None))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(text(r).await, "ok");

    let r = app
        .clone()
        .oneshot(get("/metrics", "localhost:8766", None))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()[header::CONTENT_TYPE],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    assert!(text(r).await.contains("sms_mcp_link_connected 1"));

    let r = app.oneshot(get("/", "localhost:8766", None)).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(
        r.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    assert!(
        r.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("default-src 'none'")
    );
    assert!(text(r).await.contains("sms-mcp status"));
}

#[tokio::test]
async fn a_configured_token_is_required_on_every_route() {
    let app = app("0.0.0.0:8766", Some(TOKEN), &[]);
    for path in ["/", "/metrics", "/healthz"] {
        let r = app
            .clone()
            .oneshot(get(path, "phone.example", None))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path} without token");
        assert_eq!(r.headers()[header::WWW_AUTHENTICATE], "Bearer");

        let r = app
            .clone()
            .oneshot(get(
                path,
                "phone.example",
                Some("Bearer wrong-token-000000"),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path} wrong token");

        let r = app
            .clone()
            .oneshot(get(path, "phone.example", Some(&format!("Bearer {TOKEN}"))))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path} with token");
    }
}

#[tokio::test]
async fn loopback_refuses_foreign_host_headers() {
    let app = app("127.0.0.1:8766", None, &["status.internal".to_string()]);
    for (host, expected) in [
        ("localhost:8766", StatusCode::OK),
        ("127.0.0.1:8766", StatusCode::OK),
        ("[::1]:8766", StatusCode::OK),
        ("status.internal", StatusCode::OK),
        ("evil.example", StatusCode::FORBIDDEN),
        ("localhost.evil.example:8766", StatusCode::FORBIDDEN),
    ] {
        let r = app
            .clone()
            .oneshot(get("/metrics", host, None))
            .await
            .unwrap();
        assert_eq!(r.status(), expected, "Host: {host}");
    }
}

#[tokio::test]
async fn a_published_prompt_appears_and_clears() {
    let (tx, rx) = login_prompt_channel();
    let app = webstatus::router(
        "127.0.0.1:8766".parse().unwrap(),
        Arc::new(FakeStatusSource::new(login_pending())),
        rx,
        None,
        &[],
    );
    let page = |app: Router| async move {
        text(app.oneshot(get("/", "localhost", None)).await.unwrap()).await
    };

    assert!(!page(app.clone()).await.contains("WDJB-MJHT"));
    tx.send_replace(Some(LoginPrompt {
        verification_uri: "https://example.test/device".into(),
        user_code: "WDJB-MJHT".into(),
        expires_at: Instant::now() + Duration::from_secs(900),
    }));
    let html = page(app.clone()).await;
    assert!(
        html.contains("WDJB-MJHT") && html.contains("Expires in 15m"),
        "{html}"
    );
    tx.send_replace(None);
    assert!(!page(app).await.contains("WDJB-MJHT"));
}

/// Over a real socket. Run with `--nocapture` to see the page and metrics samples.
#[tokio::test]
async fn serves_over_a_real_socket() {
    let source = Arc::new(FakeStatusSource::new(connected()));
    let (tx, rx) = login_prompt_channel();
    let listener = webstatus::listen("127.0.0.1:0".parse().unwrap(), None)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(webstatus::serve_on(
        listener,
        source.clone(),
        rx,
        None,
        Vec::new(),
    ));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let fetch = |path: &'static str| {
        let client = client.clone();
        async move {
            let r = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert!(r.status().is_success(), "{path}: {}", r.status());
            r.text().await.unwrap()
        }
    };

    assert_eq!(fetch("/healthz").await, "ok");
    let html = fetch("/").await;
    assert!(html.contains("Connected"));
    println!("--- GET / (connected)\n{html}");
    let metrics = fetch("/metrics").await;
    assert!(metrics.contains("sms_mcp_unread_total 3"));
    println!("--- GET /metrics (connected)\n{metrics}");

    source.set(login_pending());
    tx.send_replace(Some(LoginPrompt {
        verification_uri: "https://example.test/device".into(),
        user_code: "WDJB-MJHT".into(),
        expires_at: Instant::now() + Duration::from_secs(900),
    }));
    let html = fetch("/").await;
    assert!(html.contains("WDJB-MJHT"));
    println!("--- GET / (login pending)\n{html}");
    let metrics = fetch("/metrics").await;
    assert!(metrics.contains("sms_mcp_needs_login 1"));
    println!("--- GET /metrics (login pending)\n{metrics}");

    server.abort();
}

/// The refusal comes before the state directory is created, so the engine is never reached.
#[test]
fn serve_refuses_a_network_status_address_without_a_token() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let output = Command::new(env!("CARGO_BIN_EXE_sms-mcp"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--data-dir")
        .arg(t.path().join("data"))
        .args(["serve", "--status-addr", "0.0.0.0:0"])
        .env_remove("SMS_MCP_HTTP")
        .env_remove("SMS_MCP_HTTP_TOKEN")
        .env_remove("SMS_MCP_HTTP_TOKEN_FILE")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("without a bearer token"), "{stderr}");
    assert!(
        !state.exists(),
        "refused before touching the state directory"
    );
}
