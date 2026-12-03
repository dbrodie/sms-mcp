//! The status server: a page a person can open, Prometheus metrics and a liveness check. It runs
//! beside the MCP transport, whichever one is in use.
//!
//! Everything shown comes from a [`StatusSnapshot`], which holds no message content, no full phone
//! numbers, no tokens and only a masked account label. Collecting one never asks the phone for fresh
//! data, so a browser or a scraper cannot cause network traffic.
//!
//! Access follows the MCP HTTP rules (`crate::http`): a non-loopback address needs a bearer token,
//! a configured token is required on every request, and loopback servers check the `Host` header
//! against DNS rebinding.

use std::fmt::{self, Display, Write as _};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use phonelink_engine::api::engine::Engine;
use phonelink_engine::edge::SecureStore;
use tokio::net::TcpListener;
use tokio::sync::watch;

pub use crate::deviceauth::LoginPrompt;

use crate::engine_host::{SELECTED_PHONE_KEY, USER_SESSION_KEY};
use crate::http::{self, HttpOptions};
use crate::link::LinkState;
use crate::privacy::{mask_account, short_id};
use crate::sms::{SmsPhone, rfc3339_ms};
use crate::store::FileStore;

/// Seconds between automatic reloads of the status page.
const REFRESH_SECS: u32 = 5;
const METRICS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
/// Nothing on the page loads from elsewhere, and no other site may frame it.
const PAGE_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; \
                        form-action 'none'; frame-ancestors 'none'";

const ALL_LINK_STATES: [LinkState; 8] = [
    LinkState::NotSignedIn,
    LinkState::NeedsLogin,
    LinkState::Starting,
    LinkState::NoPhoneSelected,
    LinkState::Connecting,
    LinkState::Connected,
    LinkState::Disconnected,
    LinkState::StartFailed,
];

/// The state's metric label, the same name `get_status` reports.
fn state_key(s: LinkState) -> &'static str {
    match s {
        LinkState::NotSignedIn => "not_signed_in",
        LinkState::NeedsLogin => "needs_login",
        LinkState::Starting => "starting",
        LinkState::NoPhoneSelected => "no_phone_selected",
        LinkState::Connecting => "connecting",
        LinkState::Connected => "connected",
        LinkState::Disconnected => "disconnected",
        LinkState::StartFailed => "start_failed",
    }
}

fn state_label(s: LinkState) -> &'static str {
    match s {
        LinkState::NotSignedIn => "Not signed in",
        LinkState::NeedsLogin => "Needs sign-in",
        LinkState::Starting => "Starting",
        LinkState::NoPhoneSelected => "No phone selected",
        LinkState::Connecting => "Connecting",
        LinkState::Connected => "Connected",
        LinkState::Disconnected => "Disconnected",
        LinkState::StartFailed => "Start failed",
    }
}

fn state_hint(s: LinkState) -> &'static str {
    match s {
        LinkState::NotSignedIn => {
            "Run sms-mcp login with the service stopped, then start it again."
        }
        LinkState::NeedsLogin => "The stored sign-in stopped working. Sign in again.",
        LinkState::Starting => "Contacting the Microsoft services.",
        LinkState::NoPhoneSelected => {
            "Run sms-mcp pair with the service stopped, then start it again."
        }
        LinkState::Connecting => "Waiting for the phone to answer.",
        LinkState::Connected => "The phone is reachable.",
        LinkState::Disconnected => "The phone went away. Reconnecting automatically.",
        LinkState::StartFailed => "Retrying automatically. The service log has the reason.",
    }
}

fn state_tone(s: LinkState) -> &'static str {
    match s {
        LinkState::Connected => "good",
        LinkState::Starting | LinkState::Connecting | LinkState::Disconnected => "warn",
        LinkState::NotSignedIn
        | LinkState::NeedsLogin
        | LinkState::NoPhoneSelected
        | LinkState::StartFailed => "bad",
    }
}

/// What the page and the metrics show. Identifiers in here are already masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub link: LinkState,
    pub phone_connected: bool,
    pub signed_in: bool,
    /// Masked, as `j…@outlook.com`.
    pub account: Option<String>,
    /// Masked to the first 8 characters of the id.
    pub selected_phone: Option<String>,
    /// Unix milliseconds of the last message sync.
    pub last_sync_ms: Option<i64>,
    pub send_enabled: bool,
    /// `None` while the local message copy cannot be read.
    pub conversations: Option<u64>,
    pub unread: Option<u64>,
    pub uptime: Duration,
}

impl StatusSnapshot {
    pub fn needs_login(&self) -> bool {
        self.link == LinkState::NeedsLogin
    }
}

/// Where the status server gets its data.
#[async_trait]
pub trait StatusSource: Send + Sync + 'static {
    async fn snapshot(&self) -> StatusSnapshot;
}

/// The channel for the current prompt: send `Some` to show one and `None` to clear it.
pub fn login_prompt_channel() -> (
    watch::Sender<Option<LoginPrompt>>,
    watch::Receiver<Option<LoginPrompt>>,
) {
    watch::channel(None)
}

/// The token that protects the status server. It never appears in debug output.
#[derive(Clone)]
pub struct BearerToken(String);

impl BearerToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(<redacted>)")
    }
}

/// Facts read from local storage, unmasked. [`PhoneStatusSource`] masks them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalFacts {
    pub signed_in: bool,
    pub account: Option<String>,
    pub selected_phone: Option<String>,
    /// Conversations and total unread messages in the local copy.
    pub counts: Option<(u64, u64)>,
}

/// Reads [`LocalFacts`]. It may block on disk, and must not touch the network.
pub trait LocalFactsReader: Send + Sync + 'static {
    fn read(&self) -> LocalFacts;
}

/// [`LocalFactsReader`] over the engine's store and its local message copy.
pub struct EngineFacts {
    pub engine: Arc<Engine>,
    pub store: Arc<FileStore>,
}

impl LocalFactsReader for EngineFacts {
    fn read(&self) -> LocalFacts {
        let account = self
            .store
            .load_json(USER_SESSION_KEY)
            .and_then(|v| v.get("sSigninName")?.as_str().map(String::from))
            .filter(|s| !s.is_empty());
        let selected_phone = self
            .store
            .load(SELECTED_PHONE_KEY.to_string())
            .ok()
            .flatten()
            .and_then(|b| String::from_utf8(b).ok())
            .filter(|s| !s.is_empty());
        // Read directly: `SmsPhone::conversations` would trigger a refresh of the phone session.
        let counts = self
            .engine
            .clone()
            .messaging()
            .conversations()
            .ok()
            .map(|convs| {
                let unread = convs.iter().map(|c| c.unread.max(0) as u64).sum();
                (convs.len() as u64, unread)
            });
        LocalFacts {
            signed_in: self.store.has(USER_SESSION_KEY),
            account,
            selected_phone,
            counts,
        }
    }
}

/// The real [`StatusSource`]: the phone's status plus the local facts, masked here.
pub struct PhoneStatusSource {
    phone: Arc<dyn SmsPhone>,
    facts: Arc<dyn LocalFactsReader>,
    send_enabled: bool,
    started: Instant,
}

impl PhoneStatusSource {
    pub fn new(
        phone: Arc<dyn SmsPhone>,
        facts: Arc<dyn LocalFactsReader>,
        send_enabled: bool,
    ) -> Self {
        Self {
            phone,
            facts,
            send_enabled,
            started: Instant::now(),
        }
    }
}

#[async_trait]
impl StatusSource for PhoneStatusSource {
    async fn snapshot(&self) -> StatusSnapshot {
        let status = self.phone.status().await;
        let reader = self.facts.clone();
        let facts = tokio::task::spawn_blocking(move || reader.read())
            .await
            .unwrap_or_default();
        StatusSnapshot {
            link: status.link,
            phone_connected: status.connected,
            signed_in: facts.signed_in,
            account: facts.account.as_deref().map(mask_account),
            selected_phone: facts.selected_phone.as_deref().map(short_id),
            last_sync_ms: status.last_sync_ms.filter(|ms| *ms > 0),
            send_enabled: self.send_enabled,
            conversations: facts.counts.map(|(conversations, _)| conversations),
            unread: facts.counts.map(|(_, unread)| unread),
            uptime: self.started.elapsed(),
        }
    }
}

/// A [`StatusSource`] for tests: it returns whatever was last set.
pub struct FakeStatusSource(Mutex<StatusSnapshot>);

impl FakeStatusSource {
    pub fn new(snapshot: StatusSnapshot) -> Self {
        Self(Mutex::new(snapshot))
    }

    pub fn set(&self, snapshot: StatusSnapshot) {
        *self.0.lock().unwrap() = snapshot;
    }
}

#[async_trait]
impl StatusSource for FakeStatusSource {
    async fn snapshot(&self) -> StatusSnapshot {
        self.0.lock().unwrap().clone()
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn format_uptime(d: Duration) -> String {
    let s = d.as_secs();
    let (days, hours, mins, secs) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60, s % 60);
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

fn yes_no(v: bool) -> &'static str {
    if v { "Yes" } else { "No" }
}

fn login_box(prompt: &LoginPrompt, now: Instant) -> String {
    let uri = escape(&prompt.verification_uri);
    // Only a web address becomes a link; anything else is shown as plain text.
    let target = if prompt.verification_uri.starts_with("https://") {
        format!(r#"<a href="{uri}" target="_blank" rel="noreferrer noopener">{uri}</a>"#)
    } else {
        uri
    };
    let mins = prompt
        .expires_at
        .saturating_duration_since(now)
        .as_secs()
        .div_ceil(60)
        .max(1);
    format!(
        r#"<section class="login"><h2>Sign in</h2><p>Open {target} and enter code</p><p class="code">{code}</p><p class="muted">Expires in {mins}m</p></section>"#,
        code = escape(&prompt.user_code),
    )
}

const PAGE_STYLE: &str = "\
:root{color-scheme:light dark;--bg:#f5f6f8;--card:#fff;--text:#1c2024;--muted:#60646c;\
--line:#e0e2e7;--good:#1a7f4b;--warn:#a15c00;--bad:#c62a2f;--accent:#2457c5}\
@media(prefers-color-scheme:dark){:root{--bg:#111316;--card:#1a1d21;--text:#edeef0;\
--muted:#a0a5ad;--line:#2e3238;--good:#4cc38a;--warn:#f1a10d;--bad:#ff6369;--accent:#8fb3ff}}\
*{box-sizing:border-box}\
body{margin:0;padding:2rem 1rem;background:var(--bg);color:var(--text);\
font:16px/1.5 system-ui,-apple-system,'Segoe UI',Roboto,sans-serif}\
main{max-width:34rem;margin:0 auto}\
h1{font-size:1.25rem;margin:0 0 1rem}\
h2{font-size:1rem;margin:0 0 .25rem}\
p{margin:0}\
section{background:var(--card);border:1px solid var(--line);border-radius:10px;\
padding:1rem 1.25rem;margin-bottom:1rem}\
.state{display:flex;align-items:center;gap:.6rem;font-size:1.15rem;font-weight:600}\
.dot{width:.7rem;height:.7rem;border-radius:50%;background:currentColor;flex:none}\
.good{color:var(--good)}.warn{color:var(--warn)}.bad{color:var(--bad)}\
.muted{color:var(--muted);font-size:.875rem}\
.login{border:2px solid var(--accent)}\
.login a{color:var(--accent);overflow-wrap:anywhere}\
.code{font:700 1.75rem/1.3 ui-monospace,Menlo,Consolas,monospace;letter-spacing:.08em;\
margin:.35rem 0}\
dl{display:grid;grid-template-columns:auto 1fr;gap:.4rem 1.5rem;margin:0}\
dt{color:var(--muted)}\
dd{margin:0;text-align:right;overflow-wrap:anywhere}";

/// The status page. An expired sign-in prompt is left out.
pub fn render_html(
    snapshot: &StatusSnapshot,
    prompt: Option<&LoginPrompt>,
    now: Instant,
) -> String {
    let login = prompt
        .filter(|p| p.expires_at > now)
        .map(|p| login_box(p, now))
        .unwrap_or_default();
    let dash = || "—".to_string();
    let rows = [
        (
            "Phone connected",
            yes_no(snapshot.phone_connected).to_string(),
        ),
        (
            "Selected phone",
            snapshot.selected_phone.as_deref().map_or_else(dash, escape),
        ),
        (
            "Account",
            snapshot.account.as_deref().map_or_else(dash, escape),
        ),
        (
            "Last sync",
            snapshot.last_sync_ms.map_or_else(dash, rfc3339_ms),
        ),
        ("Sending enabled", yes_no(snapshot.send_enabled).to_string()),
        ("Uptime", format_uptime(snapshot.uptime)),
    ]
    .iter()
    .fold(String::new(), |mut out, (label, value)| {
        let _ = write!(out, "<dt>{label}</dt><dd>{value}</dd>");
        out
    });
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="refresh" content="{REFRESH_SECS}">
<title>sms-mcp: {label}</title>
<style>{PAGE_STYLE}</style>
</head>
<body>
<main>
<h1>sms-mcp status</h1>
{login}<section><p class="state {tone}"><span class="dot"></span>{label}</p><p class="muted">{hint}</p></section>
<section><dl>{rows}</dl></section>
<p class="muted">Refreshes every {REFRESH_SECS} seconds.</p>
</main>
</body>
</html>
"#,
        label = state_label(snapshot.link),
        tone = state_tone(snapshot.link),
        hint = escape(state_hint(snapshot.link)),
    )
}

fn gauge(out: &mut String, name: &str, help: &str, value: impl Display) {
    let _ = writeln!(
        out,
        "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}"
    );
}

/// The metrics in Prometheus text format 0.0.4. Values that are unknown are left out.
pub fn render_metrics(s: &StatusSnapshot) -> String {
    let mut out = String::new();
    gauge(&mut out, "sms_mcp_up", "The service is running.", 1);
    gauge(
        &mut out,
        "sms_mcp_link_connected",
        "The link to the phone is connected.",
        u8::from(s.link == LinkState::Connected && s.phone_connected),
    );
    out.push_str(
        "# HELP sms_mcp_link_state The current link state (1 for the current state).\n\
         # TYPE sms_mcp_link_state gauge\n",
    );
    for state in ALL_LINK_STATES {
        let _ = writeln!(
            out,
            "sms_mcp_link_state{{state=\"{}\"}} {}",
            state_key(state),
            u8::from(state == s.link)
        );
    }
    gauge(
        &mut out,
        "sms_mcp_signed_in",
        "A Microsoft sign-in is stored.",
        u8::from(s.signed_in),
    );
    gauge(
        &mut out,
        "sms_mcp_needs_login",
        "The service needs an interactive sign-in.",
        u8::from(s.needs_login()),
    );
    gauge(
        &mut out,
        "sms_mcp_send_enabled",
        "The send_sms tool is enabled.",
        u8::from(s.send_enabled),
    );
    if let Some(ms) = s.last_sync_ms {
        gauge(
            &mut out,
            "sms_mcp_last_sync_timestamp_seconds",
            "Unix time of the last message sync.",
            ms as f64 / 1000.0,
        );
    }
    if let Some(n) = s.conversations {
        gauge(
            &mut out,
            "sms_mcp_conversations_total",
            "Conversations in the local copy.",
            n,
        );
    }
    if let Some(n) = s.unread {
        gauge(
            &mut out,
            "sms_mcp_unread_total",
            "Unread messages in the local copy.",
            n,
        );
    }
    gauge(
        &mut out,
        "sms_mcp_uptime_seconds",
        "Seconds since the service started.",
        s.uptime.as_secs(),
    );
    out
}

#[derive(Clone)]
struct AppState {
    source: Arc<dyn StatusSource>,
    login_prompt: watch::Receiver<Option<LoginPrompt>>,
}

async fn page(State(state): State<AppState>) -> Response {
    let snapshot = state.source.snapshot().await;
    let prompt = state.login_prompt.borrow().clone();
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_SECURITY_POLICY, PAGE_CSP),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Html(render_html(&snapshot, prompt.as_ref(), Instant::now())),
    )
        .into_response()
}

async fn metrics(State(state): State<AppState>) -> Response {
    let snapshot = state.source.snapshot().await;
    (
        [
            (header::CONTENT_TYPE, METRICS_CONTENT_TYPE),
            (header::CACHE_CONTROL, "no-store"),
        ],
        render_metrics(&snapshot),
    )
        .into_response()
}

async fn healthz() -> &'static str {
    "ok"
}

async fn require_token(
    State(token): State<Arc<BearerToken>>,
    req: Request,
    next: Next,
) -> Response {
    if http::authorized(req.headers(), &token.0) {
        next.run(req).await
    } else {
        tracing::warn!("status request without a valid bearer token refused");
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "missing or invalid bearer token\n",
        )
            .into_response()
    }
}

/// The host name of a `Host` value, in lower case and without its port.
fn host_name(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value.starts_with('[') {
        return match value.find(']') {
            Some(end) => value[..=end].to_string(),
            None => value,
        };
    }
    value.split(':').next().unwrap_or_default().to_string()
}

/// The `Host` names to accept; empty means any, as on network-facing MCP servers.
fn accepted_hosts(bind: SocketAddr, extra: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = extra.iter().map(|h| host_name(h)).collect();
    if bind.ip().is_loopback() {
        hosts.extend(["localhost", "127.0.0.1", "[::1]"].map(String::from));
        hosts.push(match bind.ip() {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        });
    }
    hosts
}

async fn require_host(State(hosts): State<Arc<Vec<String>>>, req: Request, next: Next) -> Response {
    let accepted = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| hosts.contains(&host_name(v)));
    if accepted {
        next.run(req).await
    } else {
        tracing::warn!("status request with an unexpected Host header refused");
        (StatusCode::FORBIDDEN, "unexpected Host header\n").into_response()
    }
}

/// The status routes, behind the `Host` check and the token check.
pub fn router(
    bind: SocketAddr,
    source: Arc<dyn StatusSource>,
    login_prompt: watch::Receiver<Option<LoginPrompt>>,
    auth: Option<BearerToken>,
    allowed_hosts: &[String],
) -> Router {
    let mut app = Router::new()
        .route("/", get(page))
        .route("/metrics", get(metrics))
        .route("/healthz", get(healthz))
        .with_state(AppState {
            source,
            login_prompt,
        });
    if let Some(token) = auth {
        app = app.layer(middleware::from_fn_with_state(
            Arc::new(token),
            require_token,
        ));
    }
    let hosts = accepted_hosts(bind, allowed_hosts);
    if !hosts.is_empty() {
        app = app.layer(middleware::from_fn_with_state(
            Arc::new(hosts),
            require_host,
        ));
    }
    app
}

/// Refuses the same unsafe combinations as the MCP HTTP transport.
pub fn check_bind(addr: SocketAddr, auth: Option<&BearerToken>) -> Result<()> {
    http::check_options(&HttpOptions {
        bind: addr,
        token: auth.map(|t| t.0.clone()),
        allowed_hosts: Vec::new(),
    })
}

/// Checks the address and binds it, so a bad address fails before the service starts.
pub async fn listen(addr: SocketAddr, auth: Option<&BearerToken>) -> Result<TcpListener> {
    check_bind(addr, auth)?;
    TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding the status address {addr}"))
}

/// Serves the status routes on a listener from [`listen`].
pub async fn serve_on(
    listener: TcpListener,
    source: Arc<dyn StatusSource>,
    login_prompt: watch::Receiver<Option<LoginPrompt>>,
    auth: Option<BearerToken>,
    allowed_hosts: Vec<String>,
) -> Result<()> {
    let bind = listener.local_addr()?;
    let authenticated = auth.is_some();
    let app = router(bind, source, login_prompt, auth, &allowed_hosts);
    tracing::info!(addr = %bind, auth = authenticated, "status page and metrics");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Checks the address, binds it and serves the status routes.
pub async fn serve(
    addr: SocketAddr,
    source: Arc<dyn StatusSource>,
    login_prompt: watch::Receiver<Option<LoginPrompt>>,
    auth: Option<BearerToken>,
    allowed_hosts: Vec<String>,
) -> Result<()> {
    let listener = listen(addr, auth.as_ref()).await?;
    serve_on(listener, source, login_prompt, auth, allowed_hosts).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sms::fake::FakePhone;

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

    struct FixedFacts;

    impl LocalFactsReader for FixedFacts {
        fn read(&self) -> LocalFacts {
            LocalFacts {
                signed_in: true,
                account: Some("jane.doe@outlook.com".into()),
                selected_phone: Some("0123456789abcdef".into()),
                counts: Some((2, 1)),
            }
        }
    }

    #[tokio::test]
    async fn the_real_source_masks_identifiers() {
        let source = PhoneStatusSource::new(
            Arc::new(FakePhone::with_sample_data()),
            Arc::new(FixedFacts),
            true,
        );
        let s = source.snapshot().await;
        assert_eq!(s.link, LinkState::Connected);
        assert!(s.phone_connected && s.signed_in && s.send_enabled);
        assert_eq!(s.account.as_deref(), Some("j…@outlook.com"));
        assert_eq!(s.selected_phone.as_deref(), Some("01234567"));
        assert_eq!((s.conversations, s.unread), (Some(2), Some(1)));
    }

    #[test]
    fn page_shows_the_state_without_a_prompt() {
        let html = render_html(&connected(), None, Instant::now());
        assert!(html.contains("Connected"));
        assert!(html.contains("01234567"));
        assert!(html.contains("2025-11-17T10:00:00.123Z"));
        assert!(html.contains("1h 2m"));
        assert!(html.contains(r#"http-equiv="refresh" content="5""#));
        assert!(!html.contains(r#"class="login""#));
    }

    #[test]
    fn page_loads_nothing_from_elsewhere() {
        let now = Instant::now();
        let prompt = LoginPrompt {
            verification_uri: "https://example.test/device".into(),
            user_code: "ABCD-1234".into(),
            expires_at: now + Duration::from_secs(60),
        };
        let html = render_html(&connected(), Some(&prompt), now);
        for external in ["<script", "<img", "<link", "@import", "url("] {
            assert!(!html.contains(external), "found {external}");
        }
    }

    #[test]
    fn prompt_shows_code_and_minutes_left_until_it_expires() {
        let now = Instant::now();
        let prompt = LoginPrompt {
            verification_uri: "https://example.test/device".into(),
            user_code: "ABCD-1234".into(),
            expires_at: now + Duration::from_secs(14 * 60 + 1),
        };
        let html = render_html(&connected(), Some(&prompt), now);
        assert!(html.contains(r#"href="https://example.test/device""#));
        assert!(html.contains("ABCD-1234"));
        assert!(html.contains("Expires in 15m"));

        let later = prompt.expires_at + Duration::from_secs(1);
        let html = render_html(&connected(), Some(&prompt), later);
        assert!(!html.contains("ABCD-1234"), "an expired prompt is hidden");
    }

    #[test]
    fn prompt_text_is_escaped_and_only_https_becomes_a_link() {
        let now = Instant::now();
        let prompt = LoginPrompt {
            verification_uri: "javascript:alert('x')".into(),
            user_code: "<b>1</b>".into(),
            expires_at: now + Duration::from_secs(60),
        };
        let html = render_html(&connected(), Some(&prompt), now);
        assert!(!html.contains("<a href"));
        assert!(!html.contains("<b>1</b>"));
        assert!(html.contains("&lt;b&gt;1&lt;/b&gt;"));
    }

    #[test]
    fn prompt_and_token_stay_out_of_debug_output() {
        let prompt = LoginPrompt {
            verification_uri: "https://example.test/device".into(),
            user_code: "ABCD-1234".into(),
            expires_at: Instant::now(),
        };
        assert!(!format!("{prompt:?}").contains("ABCD-1234"));
        let token = BearerToken::new("secret-token-0123456789");
        assert!(!format!("{token:?}").contains("secret"));
    }

    #[test]
    fn metrics_report_every_state_and_the_known_values() {
        let text = render_metrics(&connected());
        for line in [
            "sms_mcp_up 1",
            "sms_mcp_link_connected 1",
            "sms_mcp_link_state{state=\"connected\"} 1",
            "sms_mcp_link_state{state=\"needs_login\"} 0",
            "sms_mcp_signed_in 1",
            "sms_mcp_needs_login 0",
            "sms_mcp_send_enabled 0",
            "sms_mcp_last_sync_timestamp_seconds 1763373600.123",
            "sms_mcp_conversations_total 12",
            "sms_mcp_unread_total 3",
            "sms_mcp_uptime_seconds 3725",
        ] {
            assert!(text.lines().any(|l| l == line), "missing {line}:\n{text}");
        }
        assert_eq!(text.matches("sms_mcp_link_state{").count(), 8);
        assert!(text.contains("# TYPE sms_mcp_up gauge"));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn metrics_leave_out_unknown_values() {
        let text = render_metrics(&StatusSnapshot {
            link: LinkState::NeedsLogin,
            phone_connected: false,
            last_sync_ms: None,
            conversations: None,
            unread: None,
            ..connected()
        });
        assert!(text.contains("sms_mcp_needs_login 1"));
        assert!(text.contains("sms_mcp_link_connected 0"));
        for name in [
            "sms_mcp_last_sync_timestamp_seconds",
            "sms_mcp_conversations_total",
            "sms_mcp_unread_total",
        ] {
            assert!(!text.contains(name), "{name} should be absent");
        }
    }

    #[test]
    fn host_names_lose_their_port_and_case() {
        assert_eq!(host_name("LocalHost:8080"), "localhost");
        assert_eq!(host_name("[::1]:8080"), "[::1]");
        assert_eq!(host_name("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn bind_rules_match_the_mcp_transport() {
        let token = BearerToken::new("0123456789abcdef");
        let short = BearerToken::new("short");
        let open: SocketAddr = "0.0.0.0:8766".parse().unwrap();
        let local: SocketAddr = "127.0.0.1:8766".parse().unwrap();
        assert!(check_bind(local, None).is_ok());
        assert!(check_bind(open, Some(&token)).is_ok());
        assert!(check_bind(open, Some(&short)).is_err());
        let refused = check_bind(open, None).unwrap_err().to_string();
        assert!(refused.contains("without a bearer token"), "{refused}");
    }
}
