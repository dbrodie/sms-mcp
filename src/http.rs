//! MCP over streamable HTTP, with a bearer token.
//!
//! Rules: binding to a non-loopback address requires a token (the server refuses to start
//! otherwise); when a token is configured it is required on every request, whatever the address.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::ServerHandler;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio_util::sync::CancellationToken;

pub const MIN_TOKEN_LEN: usize = 16;

#[derive(Clone)]
pub struct HttpOptions {
    pub bind: SocketAddr,
    pub token: Option<String>,
    /// Extra `Host` values to accept (behind a reverse proxy, or a server name).
    pub allowed_hosts: Vec<String>,
}

/// Refuses unsafe combinations before anything listens.
pub fn check_options(o: &HttpOptions) -> Result<()> {
    if let Some(t) = &o.token
        && t.len() < MIN_TOKEN_LEN
    {
        bail!("the HTTP bearer token must be at least {MIN_TOKEN_LEN} characters");
    }
    if !o.bind.ip().is_loopback() && o.token.is_none() {
        bail!(
            "refusing to serve HTTP on non-loopback address {} without a bearer token: set \
             SMS_MCP_HTTP_TOKEN or SMS_MCP_HTTP_TOKEN_FILE (or --http-token-file)",
            o.bind
        );
    }
    Ok(())
}

/// The token from the environment or a file (a trailing newline is ignored).
pub fn load_token(
    env_token: Option<String>,
    file: Option<&std::path::Path>,
) -> Result<Option<String>> {
    if let Some(path) = file {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading token file {}", path.display()))?;
        let t = raw.trim().to_string();
        if t.is_empty() {
            bail!("token file {} is empty", path.display());
        }
        return Ok(Some(t));
    }
    Ok(env_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn authorized(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|given| constant_time_eq(given.trim().as_bytes(), token.as_bytes()))
}

async fn require_token(State(token): State<Arc<String>>, req: Request, next: Next) -> Response {
    if authorized(req.headers(), &token) {
        next.run(req).await
    } else {
        tracing::warn!("HTTP request without a valid bearer token refused");
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "missing or invalid bearer token\n",
        )
            .into_response()
    }
}

/// The router: MCP at `/mcp`, behind the token check when there is a token.
pub fn router<S>(
    make: impl Fn() -> S + Send + Sync + 'static,
    o: &HttpOptions,
    cancel: CancellationToken,
) -> Router
where
    S: ServerHandler + Send + 'static,
{
    let mut config = StreamableHttpServerConfig::default().with_cancellation_token(cancel);
    if !o.bind.ip().is_loopback() {
        // Host checks guard loopback servers against DNS rebinding from browsers; a network-facing
        // server is protected by the bearer token instead, and is reached under names we cannot know.
        config = if o.allowed_hosts.is_empty() {
            config.disable_allowed_hosts()
        } else {
            config.with_allowed_hosts(o.allowed_hosts.clone())
        };
    } else if !o.allowed_hosts.is_empty() {
        let mut hosts: Vec<String> = config.allowed_hosts.clone();
        hosts.extend(o.allowed_hosts.iter().cloned());
        config = config.with_allowed_hosts(hosts);
    }
    let service = StreamableHttpService::new(
        move || Ok(make()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let app = Router::new().nest_service("/mcp", service);
    match &o.token {
        Some(t) => app.layer(middleware::from_fn_with_state(
            Arc::new(t.clone()),
            require_token,
        )),
        None => app,
    }
}

pub async fn serve<S>(
    make: impl Fn() -> S + Send + Sync + 'static,
    o: HttpOptions,
    cancel: CancellationToken,
) -> Result<()>
where
    S: ServerHandler + Send + 'static,
{
    check_options(&o)?;
    let app = router(make, &o, cancel.clone());
    let listener = tokio::net::TcpListener::bind(o.bind)
        .await
        .with_context(|| format!("binding {}", o.bind))?;
    tracing::info!(addr = %listener.local_addr()?, auth = o.token.is_some(), "MCP over HTTP at /mcp");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { cancel.cancelled().await })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn opts(bind: &str, token: Option<&str>) -> HttpOptions {
        HttpOptions {
            bind: bind.parse().unwrap(),
            token: token.map(String::from),
            allowed_hosts: vec![],
        }
    }

    #[test]
    fn non_loopback_needs_a_token() {
        assert!(check_options(&opts("127.0.0.1:8080", None)).is_ok());
        assert!(check_options(&opts("[::1]:8080", None)).is_ok());
        let e = check_options(&opts("0.0.0.0:8080", None)).unwrap_err();
        assert!(e.to_string().contains("without a bearer token"));
        assert!(check_options(&opts("0.0.0.0:8080", Some("0123456789abcdef"))).is_ok());
        assert!(check_options(&opts("0.0.0.0:8080", Some("short"))).is_err());
    }

    #[test]
    fn bearer_check() {
        let mut h = HeaderMap::new();
        assert!(!authorized(&h, "0123456789abcdef"));
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer 0123456789abcdef"),
        );
        assert!(authorized(&h, "0123456789abcdef"));
        assert!(!authorized(&h, "0123456789abcdeX"));
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic 0123456789abcdef"),
        );
        assert!(!authorized(&h, "0123456789abcdef"));
    }

    #[test]
    fn token_file_wins_and_is_trimmed() {
        let t = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(t.path(), "tok-from-file-123456\n").unwrap();
        assert_eq!(
            load_token(Some("env".into()), Some(t.path()))
                .unwrap()
                .as_deref(),
            Some("tok-from-file-123456")
        );
        assert_eq!(
            load_token(Some(" env ".into()), None).unwrap().as_deref(),
            Some("env")
        );
        assert_eq!(load_token(Some("".into()), None).unwrap(), None);
    }
}
