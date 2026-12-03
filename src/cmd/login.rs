//! `login`: the Microsoft-account sign-in by device code. Shows a code to enter on any device, waits
//! for the approval and stores the tokens, then runs the engine's start sequence (enrollment → trust
//! sync) with them and stops the engine.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use phonelink_engine::edge::{MsaTokenProvider, SystemClock};
use tokio::sync::watch;

use crate::cmd::pair::render_qr;
use crate::deviceauth::{DeviceAuth, DeviceAuthError, HttpsTransport, LoginPrompt};
use crate::engine_host::Host;
use crate::http;
use crate::link::LinkState;
use crate::paths::{Dirs, ProcessLock};
use crate::privacy::short_id;
use crate::signin::{PasteJsonProvider, RefusingProvider};
use crate::store::FileStore;
use crate::webstatus::{self, BearerToken, FakeStatusSource, StatusSnapshot};

#[derive(Debug, Clone, clap::Args)]
pub struct LoginArgs {
    /// Also show the sign-in code and status on a web page here, e.g. 127.0.0.1:8766. Lets `login`
    /// run without a terminal (read the code in a browser).
    #[arg(long, env = "SMS_MCP_STATUS_ADDR")]
    pub status_addr: Option<SocketAddr>,
    /// File holding the status-page bearer token (else SMS_MCP_HTTP_TOKEN). Required for non-loopback.
    #[arg(long, env = "SMS_MCP_HTTP_TOKEN_FILE")]
    pub http_token_file: Option<PathBuf>,
    /// Extra Host header values to accept on the status page (comma-separated).
    #[arg(long, env = "SMS_MCP_ALLOWED_HOSTS", value_delimiter = ',')]
    pub allowed_hosts: Vec<String>,
}

pub async fn run(dirs: &Dirs, args: LoginArgs) -> Result<()> {
    // The sign-in code must be visible somewhere: a terminal, or the status web page.
    if !PasteJsonProvider::stdin_is_terminal() && args.status_addr.is_none() {
        bail!(
            "`sms-mcp login` needs a terminal (run with `-it` / `ssh -t`) or `--status-addr` \
             (SMS_MCP_STATUS_ADDR) to show the sign-in code on a web page."
        );
    }

    // Optional status/code web page for the duration of the sign-in.
    let status_auth = if args.status_addr.is_some() {
        http::load_token(
            std::env::var("SMS_MCP_HTTP_TOKEN").ok(),
            args.http_token_file.as_deref(),
        )?
        .map(BearerToken::new)
    } else {
        None
    };
    if let Some(addr) = args.status_addr {
        webstatus::check_bind(addr, status_auth.as_ref())?;
    }

    let (prompt, prompt_rx) = webstatus::login_prompt_channel();
    let status_task = match args.status_addr {
        Some(addr) => {
            let listener = webstatus::listen(addr, status_auth.as_ref()).await?;
            let source = Arc::new(FakeStatusSource::new(signing_in_snapshot()));
            let served =
                webstatus::serve_on(listener, source, prompt_rx, status_auth, args.allowed_hosts);
            eprintln!("Showing the sign-in code at http://{addr}/ as well.");
            Some(tokio::spawn(async move {
                if let Err(e) = served.await {
                    tracing::error!(error = %e, "the status server stopped");
                }
            }))
        }
        None => None,
    };

    let result = run_with_prompt(dirs, &prompt).await;
    prompt.send_replace(None);
    if let Some(t) = status_task {
        t.abort();
    }
    result
}

/// A static snapshot shown on the status page while a sign-in is in progress.
fn signing_in_snapshot() -> StatusSnapshot {
    StatusSnapshot {
        link: LinkState::NotSignedIn,
        phone_connected: false,
        signed_in: false,
        account: None,
        selected_phone: None,
        last_sync_ms: None,
        send_enabled: false,
        conversations: None,
        unread: None,
        uptime: Duration::ZERO,
    }
}

/// Runs the sign-in, publishing the pending code on `prompt` (for the status page).
pub async fn run_with_prompt(
    dirs: &Dirs,
    prompt: &watch::Sender<Option<LoginPrompt>>,
) -> Result<()> {
    dirs.ensure()?;
    let _lock = ProcessLock::acquire(&dirs.state, "login")?;
    let store = Arc::new(FileStore::open(&dirs.state)?);
    let auth = DeviceAuth::new(
        Arc::new(HttpsTransport::new()?),
        store,
        Arc::new(SystemClock),
    );

    if !has_valid_session(&auth).await? {
        sign_in(&auth, prompt).await?;
        eprintln!("Signed in to Microsoft. The sign-in is stored and renews automatically.");
    }

    if auth.account_puid().is_none() {
        bail!(
            "Microsoft's sign-in response did not include an account id, so this server cannot be \
             enrolled. The sign-in is stored, but the service cannot use it yet."
        );
    }

    enroll(dirs).await
}

/// Whether a stored sign-in still works (renewing it if needed).
async fn has_valid_session(auth: &DeviceAuth) -> Result<bool> {
    if auth.session()?.is_none() {
        return Ok(false);
    }
    match auth.access_token().await {
        Ok(_) => {
            eprintln!("The stored Microsoft sign-in is still valid.");
            Ok(true)
        }
        Err(DeviceAuthError::NeedsLogin) => {
            eprintln!("The stored Microsoft sign-in has ended. Starting a new one.");
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

async fn sign_in(auth: &DeviceAuth, prompt: &watch::Sender<Option<LoginPrompt>>) -> Result<()> {
    let start = auth.start().await?;
    eprintln!(
        "\nTo sign in, open {} on any device and enter this code:\n\n    {}\n",
        start.verification_uri, start.user_code
    );
    if let Ok(qr) = render_qr(&start.verification_uri, false) {
        eprintln!("{qr}");
    }
    eprintln!(
        "Waiting for your approval (the code is valid for {} minutes)…",
        start.expires_in.as_secs() / 60
    );

    let outcome = tokio::select! {
        r = auth.wait_for_approval(&start, prompt) => r.map_err(anyhow::Error::from),
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("interrupted")),
    };
    prompt.send_replace(None);
    outcome
}

/// Registers this server with the account through the engine's start sequence.
async fn enroll(dirs: &Dirs) -> Result<()> {
    let host = Host::build(dirs, Arc::new(RefusingProvider::default()))?;
    eprintln!("Registering this server with Microsoft's services…");
    let outcome = tokio::select! {
        r = host.engine.start() => r.map_err(|e| anyhow::anyhow!("enrollment failed: {e}")),
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("interrupted")),
    };
    let _ = host.engine.stop().await;
    let status = outcome?;

    if let Some(id) = &status.own_device_id {
        eprintln!("This server is enrolled as {}.", short_id(id));
    }
    match &status.phone_id {
        Some(p) => eprintln!(
            "Phone {} is selected. Start the service with `sms-mcp serve`.",
            short_id(p)
        ),
        None => eprintln!("No phone selected yet: run `sms-mcp pair`."),
    }
    Ok(())
}
