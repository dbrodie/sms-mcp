//! Microsoft-account sign-in by OAuth device code: show a short code, wait for the user to approve
//! it on any device, keep the tokens in the secure store and renew them unattended.
//!
//! The HTTP calls sit behind [`OAuthTransport`], so the whole state machine is tested offline.
//! Tokens and the device code never reach a log or a `Debug` string; only the user code and the
//! verification address are meant for people.
//!
//! [`DeviceAuth`] is the engine's `MsaTokenProvider`: see
//! `docs/research/04-device-code-injection.md`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use async_trait::async_trait;
use phonelink_engine::edge::{Clock, MsaTokenError, MsaTokenProvider, SecureStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, watch};

use crate::signin::RUN_LOGIN_AGAIN;

/// Phone Link's Microsoft-account client id.
pub const CLIENT_ID: &str = "8CF55838-E496-42C5-829B-F8D6945288F3";
/// The DCG control-plane scope.
pub const SCOPE: &str = "service::msatoken.dcg.microsoft.com::MBI_SSL";
pub const CONNECT_URL: &str = "https://login.live.com/oauth20_connect.srf";
pub const TOKEN_URL: &str = "https://login.live.com/oauth20_token.srf";
/// The secure-store key of the device-code session.
pub const SESSION_KEY: &str = "deviceauth/session";

const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Renew an access token this long before it expires.
const REFRESH_LEEWAY: Duration = Duration::from_secs(5 * 60);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(5);
/// RFC 8628 §3.5: each `slow_down` adds five seconds.
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
const MAX_INTERVAL: Duration = Duration::from_secs(60);

/// The sign-in prompt to show the user while a device code is waiting for approval.
/// The one canonical type; the status page (`crate::webstatus`) reuses it.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginPrompt {
    pub verification_uri: String,
    pub user_code: String,
    pub expires_at: Instant,
}

impl std::fmt::Debug for LoginPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The user code is shown to the user, but kept out of debug logs by default.
        f.debug_struct("LoginPrompt")
            .field("verification_uri", &self.verification_uri)
            .field("user_code", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DeviceAuthError {
    #[error("could not reach Microsoft's sign-in service: {0}")]
    Network(String),
    #[error("the sign-in code expired before it was approved; run `sms-mcp login` again")]
    Expired,
    #[error("the sign-in was declined")]
    Declined,
    #[error("{RUN_LOGIN_AGAIN}")]
    NeedsLogin,
    #[error("Microsoft's sign-in service refused the request: {0}")]
    Service(String),
    #[error("unexpected answer from Microsoft's sign-in service: {0}")]
    InvalidResponse(String),
    #[error("secure store: {0}")]
    Store(String),
}

/// One HTTP response.
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub body: String,
}

/// The HTTP seam: posts a form and returns the response. `Err` means no HTTP response arrived.
#[async_trait]
pub trait OAuthTransport: Send + Sync {
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpReply, String>;
}

/// The production transport. Redirects are refused so a form is only ever sent to the given URL.
pub struct HttpsTransport(reqwest::Client);

impl HttpsTransport {
    pub fn new() -> Result<Self, DeviceAuthError> {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map(Self)
            .map_err(|e| DeviceAuthError::Network(e.without_url().to_string()))
    }
}

#[async_trait]
impl OAuthTransport for HttpsTransport {
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpReply, String> {
        let response = self
            .0
            .post(url)
            .form(form)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| e.without_url().to_string())?;
        Ok(HttpReply { status, body })
    }
}

/// A started device-code sign-in. `Debug` leaves the device code out.
pub struct DeviceCodeStart {
    device_code: String,
    pub verification_uri: String,
    pub user_code: String,
    pub expires_in: Duration,
    pub interval: Duration,
}

impl fmt::Debug for DeviceCodeStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCodeStart")
            .field("verification_uri", &self.verification_uri)
            .field("user_code", &self.user_code)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

/// The stored tokens. `Debug` shows only the expiry.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredSession {
    access_token: String,
    refresh_token: String,
    /// Unix seconds.
    pub expires_at: u64,
    /// The token response's `user_id`, which the engine uses as its local account key.
    // TODO: confirm in the first user-present login that Microsoft returns `user_id` for this flow.
    // Without it the engine reports that the account needs a sign-in and cannot enroll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
}

impl fmt::Debug for StoredSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSession")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The result of one poll of the token endpoint.
#[derive(Debug)]
pub enum PollOutcome {
    Pending,
    SlowDown,
    Approved,
}

/// What the token endpoint answered.
enum TokenAnswer {
    Tokens(Value),
    Error(String),
}

fn number(v: &Value, key: &str) -> Option<u64> {
    match v.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Classifies a response. Server failures count as network trouble, which callers may retry.
/// Only the OAuth `error` code is kept, never the response body.
fn read_answer(reply: HttpReply) -> Result<TokenAnswer, DeviceAuthError> {
    if reply.status >= 500 {
        return Err(DeviceAuthError::Network(format!("HTTP {}", reply.status)));
    }
    let body: Value = serde_json::from_str(&reply.body).map_err(|_| {
        DeviceAuthError::InvalidResponse(format!("HTTP {} without JSON", reply.status))
    })?;
    if let Some(code) = text(&body, "error") {
        return Ok(TokenAnswer::Error(code));
    }
    if (200..300).contains(&reply.status) {
        return Ok(TokenAnswer::Tokens(body));
    }
    Err(DeviceAuthError::InvalidResponse(format!(
        "HTTP {} without an error code",
        reply.status
    )))
}

/// Device-code sign-in and token renewal over a secure store.
pub struct DeviceAuth {
    transport: Arc<dyn OAuthTransport>,
    store: Arc<dyn SecureStore>,
    clock: Arc<dyn Clock>,
    /// Refresh tokens can rotate, so only one renewal runs at a time.
    refresh_lock: Mutex<()>,
    /// The service rejected the current access token: renew it at the next request.
    force_refresh: AtomicBool,
}

impl DeviceAuth {
    pub fn new(
        transport: Arc<dyn OAuthTransport>,
        store: Arc<dyn SecureStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            transport,
            store,
            clock,
            refresh_lock: Mutex::new(()),
            force_refresh: AtomicBool::new(false),
        }
    }

    fn now(&self) -> u64 {
        self.clock
            .now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    async fn post(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpReply, DeviceAuthError> {
        self.transport
            .post_form(url, form)
            .await
            .map_err(DeviceAuthError::Network)
    }

    /// Asks Microsoft for a new device code.
    pub async fn start(&self) -> Result<DeviceCodeStart, DeviceAuthError> {
        let reply = self
            .post(
                CONNECT_URL,
                &[
                    ("client_id", CLIENT_ID),
                    ("scope", SCOPE),
                    ("response_type", "device_code"),
                ],
            )
            .await?;
        let body = match read_answer(reply)? {
            TokenAnswer::Tokens(body) => body,
            TokenAnswer::Error(code) => return Err(DeviceAuthError::Service(code)),
        };
        let missing = |what: &str| DeviceAuthError::InvalidResponse(format!("no {what}"));
        let verification_uri =
            text(&body, "verification_uri").ok_or_else(|| missing("verification_uri"))?;
        // This address is shown to a person who will sign in there.
        if !verification_uri.starts_with("https://") {
            return Err(DeviceAuthError::InvalidResponse(
                "the verification address is not https".into(),
            ));
        }
        Ok(DeviceCodeStart {
            device_code: text(&body, "device_code").ok_or_else(|| missing("device_code"))?,
            user_code: text(&body, "user_code").ok_or_else(|| missing("user_code"))?,
            verification_uri,
            expires_in: Duration::from_secs(
                number(&body, "expires_in").ok_or_else(|| missing("expires_in"))?,
            ),
            interval: number(&body, "interval")
                .filter(|s| *s > 0)
                .map_or(DEFAULT_INTERVAL, Duration::from_secs),
        })
    }

    /// Polls the token endpoint once; an approval stores the session.
    pub async fn poll_once(&self, start: &DeviceCodeStart) -> Result<PollOutcome, DeviceAuthError> {
        let reply = self
            .post(
                TOKEN_URL,
                &[
                    ("grant_type", DEVICE_CODE_GRANT),
                    ("client_id", CLIENT_ID),
                    ("device_code", &start.device_code),
                ],
            )
            .await?;
        match read_answer(reply)? {
            TokenAnswer::Tokens(body) => {
                self.save_tokens(&body, None)?;
                Ok(PollOutcome::Approved)
            }
            TokenAnswer::Error(code) => match code.as_str() {
                "authorization_pending" => Ok(PollOutcome::Pending),
                "slow_down" => Ok(PollOutcome::SlowDown),
                "expired_token" => Err(DeviceAuthError::Expired),
                "authorization_declined" | "access_denied" => Err(DeviceAuthError::Declined),
                _ => Err(DeviceAuthError::Service(code)),
            },
        }
    }

    /// Publishes the prompt and polls until the code is approved, refused or expired. The prompt is
    /// withdrawn on every outcome.
    pub async fn wait_for_approval(
        &self,
        start: &DeviceCodeStart,
        prompt: &watch::Sender<Option<LoginPrompt>>,
    ) -> Result<(), DeviceAuthError> {
        prompt.send_replace(Some(LoginPrompt {
            verification_uri: start.verification_uri.clone(),
            user_code: start.user_code.clone(),
            expires_at: Instant::now() + start.expires_in,
        }));
        let result = self.poll_until_done(start).await;
        prompt.send_replace(None);
        result
    }

    async fn poll_until_done(&self, start: &DeviceCodeStart) -> Result<(), DeviceAuthError> {
        let deadline = tokio::time::Instant::now() + start.expires_in;
        let mut interval = start.interval;
        loop {
            tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + interval)).await;
            if tokio::time::Instant::now() >= deadline {
                return Err(DeviceAuthError::Expired);
            }
            match self.poll_once(start).await {
                Ok(PollOutcome::Approved) => return Ok(()),
                Ok(PollOutcome::Pending) => {}
                // RFC 8628 §3.5 also asks for a longer interval after a connection failure.
                Ok(PollOutcome::SlowDown) | Err(DeviceAuthError::Network(_)) => {
                    interval = (interval + SLOW_DOWN_STEP).min(MAX_INTERVAL);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The stored session. An unreadable one counts as none, so the user is asked to sign in again.
    pub fn session(&self) -> Result<Option<StoredSession>, DeviceAuthError> {
        let bytes = self
            .store
            .load(SESSION_KEY.to_string())
            .map_err(|e| DeviceAuthError::Store(e.to_string()))?;
        Ok(bytes.and_then(|b| serde_json::from_slice(&b).ok()))
    }

    /// A valid access token, renewed first when it is close to expiry. `NeedsLogin` means only a new
    /// `sms-mcp login` can help; network trouble leaves the stored session in place.
    pub async fn access_token(&self) -> Result<String, DeviceAuthError> {
        let _one_at_a_time = self.refresh_lock.lock().await;
        let session = self.session()?.ok_or(DeviceAuthError::NeedsLogin)?;
        let now = self.now();
        let forced = self.force_refresh.swap(false, Ordering::SeqCst);
        if !forced && session.expires_at > now + REFRESH_LEEWAY.as_secs() {
            return Ok(session.access_token);
        }
        match self.refresh(&session).await {
            Ok(renewed) => Ok(renewed.access_token),
            Err(e @ DeviceAuthError::Network(_)) => {
                self.force_refresh.store(forced, Ordering::SeqCst);
                if session.expires_at > now {
                    tracing::warn!(
                        "could not renew the sign-in yet; the current token is still valid"
                    );
                    Ok(session.access_token)
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn refresh(&self, session: &StoredSession) -> Result<StoredSession, DeviceAuthError> {
        let reply = self
            .post(
                TOKEN_URL,
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", CLIENT_ID),
                    ("scope", SCOPE),
                    ("refresh_token", &session.refresh_token),
                ],
            )
            .await?;
        match read_answer(reply)? {
            TokenAnswer::Tokens(body) => self.save_tokens(&body, Some(session)),
            TokenAnswer::Error(code)
                if code == "invalid_grant" || code == "interaction_required" =>
            {
                tracing::warn!(error = %code, "the stored sign-in was refused");
                self.store
                    .delete(SESSION_KEY.to_string())
                    .map_err(|e| DeviceAuthError::Store(e.to_string()))?;
                Err(DeviceAuthError::NeedsLogin)
            }
            TokenAnswer::Error(code) => Err(DeviceAuthError::Service(code)),
        }
    }

    /// Stores a token response. A renewal keeps what its response leaves out from `previous`.
    fn save_tokens(
        &self,
        body: &Value,
        previous: Option<&StoredSession>,
    ) -> Result<StoredSession, DeviceAuthError> {
        let missing = |what: &str| DeviceAuthError::InvalidResponse(format!("no {what}"));
        let session = StoredSession {
            access_token: text(body, "access_token").ok_or_else(|| missing("access_token"))?,
            refresh_token: text(body, "refresh_token")
                .or_else(|| previous.map(|p| p.refresh_token.clone()))
                .ok_or_else(|| missing("refresh_token"))?,
            expires_at: self.now()
                + number(body, "expires_in").ok_or_else(|| missing("expires_in"))?,
            account_id: text(body, "user_id")
                .or_else(|| previous.and_then(|p| p.account_id.clone())),
        };
        let bytes =
            serde_json::to_vec(&session).map_err(|e| DeviceAuthError::Store(e.to_string()))?;
        self.store
            .store(SESSION_KEY.to_string(), bytes)
            .map_err(|e| DeviceAuthError::Store(e.to_string()))?;
        Ok(session)
    }
}

#[async_trait]
impl MsaTokenProvider for DeviceAuth {
    /// Only the DCG scope is available. The strong-auth scope the engine tries after an enrollment
    /// 401 is refused without asking for a new sign-in, which would not help.
    async fn access_token(&self, scope: &str) -> Result<String, MsaTokenError> {
        if scope != SCOPE {
            return Err(MsaTokenError::Failed(format!(
                "the device-code sign-in has no token for scope {scope}"
            )));
        }
        DeviceAuth::access_token(self).await.map_err(|e| match e {
            DeviceAuthError::NeedsLogin => MsaTokenError::NeedsLogin(RUN_LOGIN_AGAIN.into()),
            DeviceAuthError::Network(_) => MsaTokenError::Network,
            other => MsaTokenError::Failed(other.to_string()),
        })
    }

    fn account_puid(&self) -> Option<String> {
        self.session().ok().flatten()?.account_id
    }

    fn invalidate(&self, scope: &str) {
        if scope == SCOPE {
            self.force_refresh.store(true, Ordering::SeqCst);
        }
    }
}
