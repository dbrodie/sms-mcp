//! `serve`: the engine under the reconnect supervisor, and the MCP server (stdio or HTTP).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rmcp::ServiceExt;
use tokio_util::sync::CancellationToken;

use crate::engine_host::{EngineCtl, EnginePhone, Host, PhoneConfig, bridge_events};
use crate::http::{self, HttpOptions};
use crate::link::{PolicyConfig, Supervisor};
use crate::mcp::{ServerOptions, SmsServer};
use crate::paths::{Dirs, ProcessLock};
use crate::signin::RefusingProvider;
use crate::webstatus::{self, BearerToken, EngineFacts, PhoneStatusSource};

#[derive(Debug, Clone, clap::Args)]
pub struct ServeArgs {
    /// Serve MCP over streamable HTTP on this address (at `/mcp`) instead of stdio, e.g. 127.0.0.1:8765.
    #[arg(long, env = "SMS_MCP_HTTP")]
    pub http: Option<SocketAddr>,
    /// Serve the status page and Prometheus metrics on this address, e.g. 127.0.0.1:8766.
    #[arg(long, env = "SMS_MCP_STATUS_ADDR")]
    pub status_addr: Option<SocketAddr>,
    /// File holding the HTTP bearer token (else SMS_MCP_HTTP_TOKEN). Required for non-loopback addresses.
    #[arg(long, env = "SMS_MCP_HTTP_TOKEN_FILE")]
    pub http_token_file: Option<PathBuf>,
    /// Extra Host header values to accept over HTTP (comma-separated).
    #[arg(long, env = "SMS_MCP_ALLOWED_HOSTS", value_delimiter = ',')]
    pub allowed_hosts: Vec<String>,
    /// Enable the send_sms tool (it is disabled by default: sending costs money and reaches people).
    #[arg(long, env = "SMS_MCP_ALLOW_SEND", value_parser = clap::builder::BoolishValueParser::new(), default_value_t = false)]
    pub allow_send: bool,
    /// While connected, refresh the phone session this often (seconds).
    #[arg(long, default_value_t = 900)]
    pub keepalive_secs: u64,
    /// How long a tool call waits for the phone to (re)connect before using the local copy (seconds).
    #[arg(long, default_value_t = 8)]
    pub fresh_wait_secs: u64,
}

pub async fn run(dirs: &Dirs, args: ServeArgs) -> Result<()> {
    // Check the HTTP and status options before touching the engine.
    let token = if args.http.is_some() || args.status_addr.is_some() {
        http::load_token(
            std::env::var("SMS_MCP_HTTP_TOKEN").ok(),
            args.http_token_file.as_deref(),
        )?
    } else {
        None
    };
    let http_opts = match args.http {
        Some(bind) => {
            let o = HttpOptions {
                bind,
                token: token.clone(),
                allowed_hosts: args.allowed_hosts.clone(),
            };
            http::check_options(&o)?;
            Some(o)
        }
        None => None,
    };
    let status_auth = token.map(BearerToken::new);
    if let Some(addr) = args.status_addr {
        webstatus::check_bind(addr, status_auth.as_ref())?;
    }

    dirs.ensure()?;
    let _lock = ProcessLock::acquire(&dirs.state, "serve")?;
    let status_listener = match args.status_addr {
        Some(addr) => Some(webstatus::listen(addr, status_auth.as_ref()).await?),
        None => None,
    };
    let refusing = Arc::new(RefusingProvider::default());
    let host = Host::build(dirs, refusing.clone())?;
    let signed_in = host.signed_in();
    if !signed_in {
        tracing::warn!(
            "no stored sign-in: the engine is not started; tools will answer `run sms-mcp login`"
        );
    }

    let control = Arc::new(EngineCtl {
        engine: host.engine.clone(),
        refusing,
    });
    let policy = PolicyConfig {
        keepalive: Duration::from_secs(args.keepalive_secs.max(60)),
        ..Default::default()
    };
    let (supervisor, link) = Supervisor::new(control, policy, signed_in);
    bridge_events(host.events.subscribe(), link.events.clone());
    let supervisor_task = tokio::spawn(supervisor.run());

    let phone = Arc::new(EnginePhone::new(
        host.engine.clone(),
        link,
        PhoneConfig {
            fresh_wait: Duration::from_secs(args.fresh_wait_secs),
            ..Default::default()
        },
    ));
    let opts = ServerOptions {
        allow_send: args.allow_send,
        ..Default::default()
    };
    tracing::info!(send_enabled = opts.allow_send, "starting MCP server");

    // The sign-in flow publishes its prompt through this sender; it lives as long as the service.
    let (_login_prompt_tx, login_prompt_rx) = webstatus::login_prompt_channel();
    let status_task = status_listener.map(|listener| {
        let source = Arc::new(PhoneStatusSource::new(
            phone.clone(),
            Arc::new(EngineFacts {
                engine: host.engine.clone(),
                store: host.store.clone(),
            }),
            opts.allow_send,
        ));
        let served = webstatus::serve_on(
            listener,
            source,
            login_prompt_rx,
            status_auth,
            args.allowed_hosts.clone(),
        );
        tokio::spawn(async move {
            if let Err(e) = served.await {
                tracing::error!(error = %e, "the status server stopped");
            }
        })
    });

    let cancel = CancellationToken::new();
    let result = match http_opts {
        None => {
            let server = SmsServer::new(phone, opts)
                .serve(rmcp::transport::stdio())
                .await?;
            tokio::select! {
                r = server.waiting() => { r?; }
                _ = tokio::signal::ctrl_c() => {}
            }
            Ok(())
        }
        Some(o) => {
            let c = cancel.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                c.cancel();
            });
            http::serve(
                move || SmsServer::new(phone.clone(), opts.clone()),
                o,
                cancel.clone(),
            )
            .await
        }
    };

    if let Some(task) = status_task {
        task.abort();
    }
    supervisor_task.abort();
    if host.engine.current_core().is_some() {
        let _ = tokio::time::timeout(Duration::from_secs(10), host.engine.stop()).await;
    }
    result
}
