//! MCP over HTTP in-process (no socket): the bearer token is enforced and an authorised client
//! completes `initialize` and `tools/list`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use sms_mcp::http::{HttpOptions, router};
use sms_mcp::mcp::{ServerOptions, SmsServer};
use sms_mcp::sms::fake::FakePhone;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789";

fn app(token: Option<&str>, bind: &str) -> axum::Router {
    let phone = Arc::new(FakePhone::with_sample_data());
    let o = HttpOptions {
        bind: bind.parse().unwrap(),
        token: token.map(String::from),
        allowed_hosts: vec![],
    };
    router(
        move || SmsServer::new(phone.clone(), ServerOptions::default()),
        &o,
        CancellationToken::new(),
    )
}

fn post(body: serde_json::Value, auth: Option<&str>, host: &str) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("Host", host)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    if let Some(a) = auth {
        b = b.header("Authorization", a);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn init() -> serde_json::Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}})
}

async fn body_text(r: axum::response::Response) -> String {
    String::from_utf8(
        axum::body::to_bytes(r.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn token_required_when_configured() {
    let app = app(Some(TOKEN), "0.0.0.0:8765");
    let r = app
        .clone()
        .oneshot(post(init(), None, "phone.example:8765"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = app
        .clone()
        .oneshot(post(
            init(),
            Some("Bearer wrong-token-0000000"),
            "phone.example:8765",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    let r = app
        .clone()
        .oneshot(post(
            init(),
            Some(&format!("Bearer {TOKEN}")),
            "phone.example:8765",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let session = r
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());
    let body = body_text(r).await;
    assert!(body.contains("\"sms-mcp\""), "{body}");

    // tools/list on the same session.
    let mut req = post(
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        Some(&format!("Bearer {TOKEN}")),
        "phone.example:8765",
    );
    if let Some(s) = &session {
        req.headers_mut()
            .insert("mcp-session-id", s.parse().unwrap());
    }
    let r = app.clone().oneshot(req).await.unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let mut req = post(
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        Some(&format!("Bearer {TOKEN}")),
        "phone.example:8765",
    );
    if let Some(s) = &session {
        req.headers_mut()
            .insert("mcp-session-id", s.parse().unwrap());
    }
    let r = app.oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = body_text(r).await;
    assert!(
        body.contains("list_conversations") && body.contains("send_sms"),
        "{body}"
    );
}

#[tokio::test]
async fn loopback_without_token_keeps_host_check() {
    let app = app(None, "127.0.0.1:8765");
    let r = app
        .clone()
        .oneshot(post(init(), None, "localhost:8765"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    // DNS-rebinding guard: a foreign Host is refused on a loopback server.
    let r = app
        .oneshot(post(init(), None, "evil.example"))
        .await
        .unwrap();
    assert!(r.status().is_client_error(), "{}", r.status());
}
